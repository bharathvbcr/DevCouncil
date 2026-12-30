use super::*;

struct ComputedCandidates {
    candidates: Vec<(String, String)>,
    declarations: usize,
    retained: u64,
}

impl Resolver {
    pub(super) fn global_candidates(
        &self,
        cache: &RwLock<GlobalCandidateCache>,
        file: &str,
        family: LangFamily,
        name: &str,
        caller_in_type: bool,
        limits: ResolutionLimits,
    ) -> Result<Arc<GlobalCandidates>, ResolutionLimitError> {
        // Visibility is part of the cache key: unexported Go names are visible
        // from their directory, and a private Swift declaration, a non-exported
        // TS binding or a non-`pub` Rust item from another crate from nowhere
        // else. Exported names and the other families share one view.
        let hits = self.symbol_index_get(name).unwrap_or_default();
        let listed = self
            .interner
            .lookup_str(name)
            .is_some_and(|id| self.names_with_unexported.contains(&id));
        // Every asking file records its own read of each declaration's
        // visibility. The shared set below cannot do it for them: the file that
        // computes it reads nothing about its own declarations, and one of
        // those losing its export changes the answer for every other file.
        let mut hidden_somewhere = false;
        for &(path, _, _, identity) in hits {
            self.unexported_symbols
                .record_read(&(self.resolve_path(path), self.resolve_str(identity)));
            if listed
                && self
                    .unexported_symbols
                    .as_untracked()
                    .contains(&(path, identity))
            {
                hidden_somewhere = true;
                break;
            }
        }
        let dir_buf: Cow<'_, str>;
        let view = if family == LangFamily::Go && !Self::go_name_is_exported(name) {
            dir_buf = Self::parent_dir_cow(file);
            CandidateViewRef::Path(dir_buf.as_ref())
        } else if hidden_somewhere && Self::visibility_hides_from_global_rung(family) {
            match family {
                LangFamily::Rust => {
                    CandidateViewRef::RustCrateSet(self.rust_module_graph.crate_set_id(file))
                }
                _ => CandidateViewRef::Path(file),
            }
        } else {
            CandidateViewRef::Global
        };
        let key_ref = CandidateKeyRef {
            family,
            caller_in_type,
            name,
            view,
        };
        let degrade = {
            let guard = cache
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(known) = guard.sets.get(&key_ref as &dyn CandidateKeyLike) {
                let known = Arc::clone(known);
                drop(guard);
                deps::record_buckets(&known.deps);
                return Ok(known);
            }
            guard.degrade
        };

        if degrade {
            let mut guard = cache
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(known) = guard.sets.get(&key_ref as &dyn CandidateKeyLike) {
                let known = Arc::clone(known);
                drop(guard);
                deps::record_buckets(&known.deps);
                return Ok(known);
            }
            let key = key_ref.to_owned();
            let candidate_deps = deps::DepRecordGuard::push();
            let skipped = |cache: &mut GlobalCandidateCache,
                           key: CandidateKey,
                           error: ResolutionLimitError,
                           deps: Vec<u64>|
             -> Result<Arc<GlobalCandidates>, ResolutionLimitError> {
                let set = Arc::new(GlobalCandidates {
                    rows: CandidateSet::from(Vec::new()),
                    declarations: 0,
                    cap: Some(CandidateCap {
                        limit: Arc::from(error.resource),
                        looked_up: false,
                        distinct_total: 0,
                    }),
                    deps,
                });
                cache.sets.insert(key, Arc::clone(&set));
                Ok(set)
            };
            if let Err(error) = charge(
                &mut guard.visits,
                hits.len() as u64,
                limits.candidate_visits,
                "candidate visits",
            ) {
                let deps = candidate_deps.finish_sorted();
                return skipped(&mut guard, key, error, deps);
            }
            let ComputedCandidates {
                mut candidates,
                declarations,
                retained,
            } = self.compute_global_candidates_inner(hits, file, family, name, caller_in_type);
            if let Err(error) = charge(
                &mut guard.retained_bytes,
                retained,
                limits.retained_candidate_bytes,
                "retained candidate bytes",
            ) {
                let deps = candidate_deps.finish_sorted();
                return skipped(&mut guard, key, error, deps);
            }
            let mut cap = None;
            if declarations > 1 {
                let evidence = evidence_bytes_of(&candidates);
                if let Err(error) = charge(
                    &mut guard.evidence_bytes,
                    evidence,
                    limits.ambiguity_evidence_bytes,
                    "ambiguity evidence bytes",
                ) {
                    // Keep the sorted prefix, and charge what is kept so the
                    // degraded lists still add up; a list this short never
                    // refuses.
                    //
                    // `CappedGlobal` means candidates were dropped. A list already
                    // within the prefix loses nothing, so it stays the complete
                    // `AmbiguousGlobal` it was: tagging it capped would mark the
                    // graph degraded for a loss that did not happen.
                    let keep = limits.degraded_candidates.max(1);
                    if candidates.len() > keep {
                        let distinct_total = candidates.len();
                        candidates.truncate(keep);
                        cap = Some(CandidateCap {
                            limit: Arc::from(error.resource),
                            looked_up: true,
                            distinct_total,
                        });
                    }
                    guard.evidence_bytes = guard
                        .evidence_bytes
                        .saturating_add(evidence_bytes_of(&candidates));
                }
            }
            let candidates = Arc::new(GlobalCandidates {
                rows: candidates.into(),
                declarations,
                cap,
                deps: candidate_deps.finish_sorted(),
            });
            guard.sets.insert(key, Arc::clone(&candidates));
            return Ok(candidates);
        }

        // Strict parallel pass: compute candidate filtering, sorting, and
        // deduplication outside the cache lock so Rayon workers never serialize
        // on candidate construction.
        let candidate_deps = deps::DepRecordGuard::push();
        let ComputedCandidates {
            candidates,
            declarations,
            retained,
        } = self.compute_global_candidates_inner(hits, file, family, name, caller_in_type);
        let evidence = (declarations > 1).then(|| evidence_bytes_of(&candidates));
        let deps = candidate_deps.finish_sorted();

        let mut guard = cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(known) = guard.sets.get(&key_ref as &dyn CandidateKeyLike) {
            // Another worker inserted this exact key while we computed it.
            // Do not double-charge budgets; `finish_sorted()` already
            // propagated the buckets this file's own computation read.
            return Ok(Arc::clone(known));
        }
        charge(
            &mut guard.visits,
            hits.len() as u64,
            limits.candidate_visits,
            "candidate visits",
        )?;
        charge(
            &mut guard.retained_bytes,
            retained,
            limits.retained_candidate_bytes,
            "retained candidate bytes",
        )?;
        if let Some(evidence) = evidence {
            charge(
                &mut guard.evidence_bytes,
                evidence,
                limits.ambiguity_evidence_bytes,
                "ambiguity evidence bytes",
            )?;
        }
        let candidates = Arc::new(GlobalCandidates {
            rows: candidates.into(),
            declarations,
            cap: None,
            deps,
        });
        guard
            .sets
            .insert(key_ref.to_owned(), Arc::clone(&candidates));
        Ok(candidates)
    }

    fn compute_global_candidates_inner(
        &self,
        hits: &[IndexedSymbol],
        file: &str,
        family: LangFamily,
        name: &str,
        caller_in_type: bool,
    ) -> ComputedCandidates {
        let mut raw_candidates = Vec::new();
        let mut retained = 0u64;
        for &(pid, kind, candidate_family, sym_id) in hits {
            let path = self.resolve_path(pid);
            let identity = self.resolve_str(sym_id);
            if family.admits(candidate_family)
                && !Self::never_a_call_target(family, kind)
                && (candidate_family != LangFamily::Go
                    || Self::go_symbol_visible_from(file, path, name))
                && (!Self::family_needs_explicit_receiver(family)
                    || self.declared_at_file_level(path, identity))
                && self.candidate_is_visible_from(family, file, path, identity)
                && (caller_in_type
                    || kind != SymbolKind::Method
                    || !Self::method_needs_a_type_scope(family))
            {
                retained = retained.saturating_add(
                    (std::mem::size_of::<(String, String)>() + path.len() + identity.len()) as u64,
                );
                raw_candidates.push((path.to_string(), kind, identity.to_string()));
            }
        }
        if family == LangFamily::CStyle {
            if let Some(unique_impl) = Self::collapse_cstyle_header_and_unique_impl(&raw_candidates)
            {
                raw_candidates = vec![unique_impl];
            }
        }
        let mut candidates: Vec<(String, String)> = raw_candidates
            .into_iter()
            .map(|(path, _, identity)| (path, identity))
            .collect();
        let declarations = candidates.len();
        candidates.sort();
        candidates.dedup();
        ComputedCandidates {
            candidates,
            declarations,
            retained,
        }
    }

    /// Within `global_candidates` for `LangFamily::CStyle`, when surviving
    /// visible candidates all share the same bare/qualified symbol name and
    /// `SymbolKind` and consist of header declaration(s)
    /// (`.h`/`.hh`/`.hpp`/`.hxx`/`.cuh`) plus **exactly one** non-header
    /// implementation definition (`.cpp`/`.cc`/`.cxx`/`.C`/`.c`/`.m`/`.mm`/`.cu`),
    /// collapse to that unique non-header definition.
    ///
    /// Two or more non-header definitions, two or more headers with no unique
    /// non-header definition, differing qualified names, or mixed kinds
    /// (`Function` + `Method`) return `None` so they remain strictly
    /// `AmbiguousGlobal`.
    fn collapse_cstyle_header_and_unique_impl(
        candidates: &[(String, SymbolKind, String)],
    ) -> Option<(String, SymbolKind, String)> {
        let first = candidates.first()?;
        if candidates.len() <= 1 {
            return None;
        }
        let expected_kind = first.1;
        fn canonical_sym(identity: &str) -> &str {
            let tail = identity.rsplit_once("::").map_or(identity, |(_, sym)| sym);
            devmap_extract::model::cfg_copy_base(tail).unwrap_or(tail)
        }
        let expected_sym = canonical_sym(&first.2);
        let mut header_count = 0usize;
        let mut unique_impl: Option<&(String, SymbolKind, String)> = None;
        for item in candidates {
            if item.1 != expected_kind || canonical_sym(&item.2) != expected_sym {
                return None;
            }
            if cpp_using::is_cpp_header_file(&item.0) {
                header_count += 1;
            } else if cpp_using::is_cpp_impl_file(&item.0) {
                if unique_impl.is_some() {
                    return None;
                }
                unique_impl = Some(item);
            } else {
                return None;
            }
        }
        if header_count >= 1 {
            unique_impl.cloned()
        } else {
            None
        }
    }

    /// Families whose declarations carry a visibility the extractor reads into
    /// `is_exported`, and the bare-name rung must honour (S2): a Swift
    /// `private`/`fileprivate` declaration is invisible outside its file, a
    /// non-exported TS/JS module binding outside its module, and a non-`pub`
    /// Rust item outside its crate.
    ///
    /// Java is recorded too (`unexported_symbols` is filled from this), but
    /// only the bare member rung reads it: a Java `protected` member is
    /// `is_exported == false` as well as a `private` one, so hiding them from
    /// the global rung would drop a subclass's reach to a base declared in
    /// another file. See [`Self::visibility_hides_from_global_rung`].
    ///
    /// `LangFamily::CStyle` is deliberately **not** in this list: C/C++
    /// `is_exported` encodes header-API dead-code exemption (every ordinary
    /// non-`static` definition in a `.c`/`.cpp` file has `is_exported == false`),
    /// not translation-unit linkage. Instead, `index_extractions` fills
    /// `unexported_symbols` for `CStyle` solely from `Extraction::tu_private_statics`,
    /// and [`Self::visibility_hides_from_global_rung`] hides those entries from
    /// other files.
    pub(super) fn visibility_is_enforced(family: LangFamily) -> bool {
        matches!(
            family,
            LangFamily::Swift | LangFamily::JsTs | LangFamily::Rust | LangFamily::Java
        )
    }

    /// Families whose unexported declarations (or, for `CStyle`, TU-private
    /// `static` free functions) the global rung may not offer to another file.
    pub(super) fn visibility_hides_from_global_rung(family: LangFamily) -> bool {
        matches!(
            family,
            LangFamily::Swift
                | LangFamily::JsTs
                | LangFamily::Rust
                | LangFamily::CStyle
                | LangFamily::Python
        )
    }

    /// Whether a JS/TS file is a module, so that an un-exported top-level
    /// binding is private to it. A classic script shares its top-level names
    /// with every other script on the page, so for one the absence of `export`
    /// proves nothing.
    pub(super) fn is_js_module(ext: &Extraction) -> bool {
        // The extractor files one synthetic export for every file, so the
        // export list says nothing; a real `export` shows as an exported
        // non-file symbol.
        matches!(ext.language.as_str(), "typescript" | "tsx")
            || !ext.imports.is_empty()
            || ext
                .symbols
                .iter()
                .any(|sym| sym.is_exported && sym.kind != SymbolKind::File)
    }

    /// Whether `candidate` (declared in `path`) can be named from `file`.
    pub(super) fn candidate_is_visible_from(
        &self,
        family: LangFamily,
        file: &str,
        path: &str,
        identity: &str,
    ) -> bool {
        if path == file || !Self::visibility_hides_from_global_rung(family) {
            return true;
        }
        if family == LangFamily::Python {
            let bare = identity
                .rsplit("::")
                .next()
                .unwrap_or(identity)
                .rsplit('.')
                .next()
                .unwrap_or(identity);
            if bare.starts_with('_') {
                return false;
            }
        }
        if !self.unexported_symbols_contains(path, identity) {
            return true;
        }
        family == LangFamily::Rust && self.rust_module_graph.shares_crate_or_unowned(file, path)
    }

    /// Swift: whether the member `hit` (a `type_methods` entry) of the type
    /// spelled `type_name` can be reached from `file`.
    ///
    /// `type_methods` is keyed by the bare type name, so a `private struct Rng`
    /// nested in one file and a top-level `Rng` in another share a key. The
    /// member itself may be `private`, and so may the type that declares it —
    /// the type declarations named `type_name` in the hit's own file are the
    /// evidence, because the member's parent identity can lack the nesting
    /// (`Wrapper.Rng` declares `Rng.next`). A file that declares no type of that
    /// name (an `extension` of a type declared elsewhere) says nothing about
    /// the type's visibility, so the member alone decides.
    pub(super) fn swift_member_hit_is_visible_from(
        &self,
        file: &str,
        hit: (&str, &str),
        type_name: &str,
    ) -> bool {
        if !self.candidate_is_visible_from(LangFamily::Swift, file, hit.0, hit.1) {
            return false;
        }
        let mut declared = self
            .symbol_index_get(type_name)
            .into_iter()
            .flatten()
            .filter(|&&(pid, kind, family, _)| {
                self.resolve_path(pid) == hit.0
                    && family == LangFamily::Swift
                    && matches!(
                        kind,
                        SymbolKind::Class
                            | SymbolKind::Struct
                            | SymbolKind::Enum
                            | SymbolKind::Interface
                    )
            })
            .peekable();
        declared.peek().is_none()
            || declared.any(|&(pid, _, _, sym_id)| {
                self.candidate_is_visible_from(
                    LangFamily::Swift,
                    file,
                    self.resolve_path(pid),
                    self.resolve_str(sym_id),
                )
            })
    }

    /// Rust: whether the member `hit` (a `type_methods` entry) of the type
    /// spelled `type_name` can be reached from `file`.
    ///
    /// `type_methods` is keyed by the bare type name, so a private type or
    /// private method in another crate shares a key with every other namesake.
    /// Both the method symbol and any `Struct`, `Enum`, or `Trait` declaration
    /// of `type_name` in the hit's own file must be visible from `file`
    /// (`candidate_is_visible_from` allows same-crate `pub(crate)` / private
    /// items via `shares_crate_or_unowned`). A file that declares no type of
    /// that name (an `impl` block in another module of the crate) says nothing
    /// about the type's visibility, so the method alone decides.
    pub(super) fn rust_member_hit_is_visible_from(
        &self,
        file: &str,
        hit: (&str, &str),
        type_name: &str,
    ) -> bool {
        if !self.candidate_is_visible_from(LangFamily::Rust, file, hit.0, hit.1)
            && !self.rust_trait_member_is_visible_from(file, hit)
        {
            return false;
        }
        let mut declared = self
            .symbol_index_get(type_name)
            .into_iter()
            .flatten()
            .filter(|&&(pid, kind, family, _)| {
                self.resolve_path(pid) == hit.0
                    && family == LangFamily::Rust
                    && matches!(
                        kind,
                        SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Trait
                    )
            })
            .peekable();
        declared.peek().is_none()
            || declared.any(|&(pid, _, _, sym_id)| {
                self.candidate_is_visible_from(
                    LangFamily::Rust,
                    file,
                    self.resolve_path(pid),
                    self.resolve_str(sym_id),
                )
            })
    }

    /// Rust: a method declared in a `trait` block or an `impl Trait for Type`
    /// block carries no visibility of its own — it is as visible as the trait
    /// (`pub trait Speak { fn speak(&self); }` is callable from every crate
    /// that can name `Speak`). The extractor records such a method as not
    /// `pub`, because no `pub` is written on it, so [`Self::candidate_is_visible_from`]
    /// alone would hide every cross-crate trait method call (`rs.c17d`,
    /// `rs.c17e`). This reads the visibility from the trait instead: the trait
    /// block's own declaration for a trait item, and the trait the impl names
    /// for an impl item (an external trait the corpus does not index, such as
    /// `Display`, is public by construction). Whether the trait is in scope at
    /// the call site is decided separately by the method pick.
    fn rust_trait_member_is_visible_from(&self, file: &str, hit: (&str, &str)) -> bool {
        let Some(local) = hit.1.strip_prefix(&format!("{}::", hit.0)) else {
            return false;
        };
        let Some((owner, method)) = local.rsplit_once('.') else {
            return false;
        };
        // The impl table is keyed by the owner's last path segment as the
        // extractor wrote it (`Store`, or `run.Local` for a function-local
        // type); the symbol identity spells nesting with dots.
        let owner_last = owner.rsplit(['.', ':']).next().unwrap_or(owner);
        let records: Vec<&super::rust_site_scope::RustImplRecord> = [owner, owner_last]
            .into_iter()
            .collect::<BTreeSet<&str>>()
            .into_iter()
            .filter_map(|key| {
                self.rust_method_impls.get(&(
                    hit.0.to_string(),
                    key.to_string(),
                    method.to_string(),
                ))
            })
            .flatten()
            .collect();
        let trait_is_visible = |trait_name: &str, in_file: Option<&str>| {
            let mut traits = self
                .symbol_index_get(trait_name)
                .into_iter()
                .flatten()
                .filter(|&&(pid, kind, family, _)| {
                    family == LangFamily::Rust
                        && kind == SymbolKind::Trait
                        && in_file.is_none_or(|in_file| self.resolve_path(pid) == in_file)
                })
                .peekable();
            if traits.peek().is_none() {
                // A trait no indexed file declares is external, and an
                // external trait's items are public.
                return in_file.is_none();
            }
            traits.any(|&(pid, _, _, sym_id)| {
                self.candidate_is_visible_from(
                    LangFamily::Rust,
                    file,
                    self.resolve_path(pid),
                    self.resolve_str(sym_id),
                )
            })
        };
        records
            .iter()
            .filter(|record| record.symbol == hit.1)
            .any(|record| match &record.kind {
                devmap_extract::model::RustImplKind::Inherent => false,
                devmap_extract::model::RustImplKind::TraitDecl => {
                    trait_is_visible(owner_last, Some(hit.0))
                }
                devmap_extract::model::RustImplKind::TraitImpl { trait_path } => {
                    let name = trait_path.rsplit("::").next().unwrap_or(trait_path);
                    trait_is_visible(name, None)
                }
            })
    }

    /// Languages whose method is reachable by a bare name only from inside a
    /// type: a Kotlin or Swift function outside every type has no implicit
    /// receiver to dispatch on, so a method namesake is not what it calls.
    pub(super) fn method_needs_a_type_scope(family: LangFamily) -> bool {
        matches!(family, LangFamily::Kotlin | LangFamily::Swift)
    }

    /// Whether the call's enclosing symbol sits (at any depth) inside a type.
    /// Computed only for the families that ask; it is `false` elsewhere.
    pub(super) fn call_is_inside_a_type(
        &self,
        file: &str,
        family: LangFamily,
        caller: Option<&str>,
    ) -> bool {
        if !Self::method_needs_a_type_scope(family) {
            return false;
        }
        let mut scope = caller.unwrap_or(file).to_string();
        for _ in 0..1024 {
            if scope == file {
                return false;
            }
            let is_type = self.symbol_index_get(&scope).is_some_and(|hits| {
                hits.iter().any(|&(pid, kind, _, sym_id)| {
                    self.resolve_path(pid) == file
                        && self.resolve_str(sym_id) == scope
                        && matches!(
                            kind,
                            SymbolKind::Class
                                | SymbolKind::Struct
                                | SymbolKind::Enum
                                | SymbolKind::Interface
                                | SymbolKind::Trait
                                | SymbolKind::Module
                        )
                })
            });
            if is_type {
                return true;
            }
            match self.symbol_parents_get(file, &scope) {
                Some(parent) => scope = parent.to_string(),
                None => return false,
            }
        }
        false
    }

    /// Whether `family` supports unqualified calls on `this`/`self` to member methods.
    pub(super) fn family_has_implicit_this(family: LangFamily) -> bool {
        matches!(
            family,
            LangFamily::Kotlin
                | LangFamily::Java
                | LangFamily::Swift
                | LangFamily::Ruby
                | LangFamily::Scala
                | LangFamily::CSharp
                | LangFamily::CStyle
                | LangFamily::Dart
        )
    }

    /// Whether the bare-name rung must decline the one namesake it found
    /// because the call is written in plain C and the namesake is a method.
    ///
    /// C has no methods and no implicit `this`, so a bare `name()` in plain C
    /// source never calls a `SymbolKind::Method` of C++, Objective-C or CUDA,
    /// although `CStyle` is one family for all four. The caller's effective
    /// language is read from `code_language_of(&ext.language, &ext.engine)`:
    /// `.c` files and plain-C `.h` headers answer `"c"` (gated), whereas `.C`
    /// files and C++ `.h` headers re-parsed under `tree-sitter-cpp` answer
    /// `"cpp"` (not gated, so implicit-`this` calls keep binding).
    ///
    /// This is a post-lookup refusal, never a change to the candidate set: the
    /// set is built and charged exactly as before (one cache entry and one
    /// budget charge per name, whoever calls it), the gate runs only on a set
    /// that already reduced to one declaration, and so it can only remove an
    /// edge. The kind is read from `symbol_index`, which carries it per
    /// declaration. A mixed method-and-function set has two declarations,
    /// never reaches here, and stays ambiguous as before.
    pub(super) fn plain_c_caller_declines_method(
        &self,
        family: LangFamily,
        effective_lang: &str,
        name: &str,
        target_file: &str,
        target_identity: &str,
    ) -> bool {
        if family != LangFamily::CStyle || effective_lang != "c" {
            return false;
        }
        let mut kinds = self
            .symbol_index_get(name)
            .into_iter()
            .flatten()
            .filter(|&&(pid, _, _, sym_id)| {
                self.resolve_path(pid) == target_file && self.resolve_str(sym_id) == target_identity
            })
            .map(|&(_, kind, _, _)| kind);
        kinds.next().is_some_and(|first| {
            first == SymbolKind::Method && kinds.all(|kind| kind == SymbolKind::Method)
        })
    }

    /// Whether `caller_symbol` is inside a type that inherits (directly or
    /// transitively) from a supertype not declared in the index.
    pub(super) fn has_external_supertype(
        &self,
        file: &str,
        family: LangFamily,
        caller_symbol: Option<&str>,
    ) -> bool {
        let Some(caller) = caller_symbol else {
            return false;
        };
        let Some(enclosing) = self.self_type_at(file, family, caller) else {
            return false;
        };
        let mut frontier = vec![enclosing];
        let mut visited = BTreeSet::new();
        for _ in 0..Self::HERITAGE_WALK_MAX_DEPTH {
            let mut next = Vec::new();
            for type_name in frontier {
                if !visited.insert(type_name.clone()) {
                    continue;
                }
                if let Some(bases) = self.supertypes.get(&(family, type_name)) {
                    for base in bases {
                        if !self.declares_type(family, base) {
                            return true;
                        }
                        if !visited.contains(base) {
                            next.push(base.clone());
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        false
    }

    /// Whether the package scope containing `file` declares `name`.
    pub(super) fn package_scope_declares(&self, file: &str, name: &str) -> bool {
        if let Some(package) = self.jvm_package_by_file.get(file) {
            if let Some(files) = self
                .jvm_package_symbols
                .get(&(package.clone(), name.to_string()))
            {
                return !files.is_empty();
            }
        }
        false
    }

    /// Evidence about a bare callee name that outranks its spelling matching a
    /// repository declaration (S2): this file imports the name from a package
    /// or from a repo-relative path that is not indexed, or it is a builtin or
    /// a host global of the language. Each such name is classified by
    /// `classify_unresolved` instead of being bound to a namesake.
    pub(super) fn bare_name_has_other_evidence(
        &self,
        file: &str,
        family: LangFamily,
        name: &str,
        caller_symbol: Option<&str>,
    ) -> bool {
        self.file_scope_declares(file, name)
            || caller_symbol.is_some_and(|scope| self.scope_declares_local(file, scope, name))
            || self.names_a_non_local_import(file, name)
            || self.names_a_builtin(family, name)
            || crate::builtins::host_global_environment(family, name).is_some()
            || (Self::family_has_implicit_this(family)
                && self.has_external_supertype(file, family, caller_symbol)
                && !self.package_scope_declares(file, name))
    }

    /// Whether `name` is a builtin of the language that this repository does not
    /// declare itself.
    ///
    /// The veto is for C and PowerShell. A C function reached through
    /// `#include` and a PowerShell one loaded with `Import-Module` leave no
    /// import that binds the name, so the only rung that finds a repository's
    /// own `log`, `poll` or `Get-Service` is the global one, and a table hit
    /// would close it. A repository that declares the name is the authority on
    /// it: C links to its own definition, and a PowerShell function takes
    /// precedence over a cmdlet of the same name. The other families' tables
    /// hold names an import or the scope walk finds first.
    pub(super) fn names_a_builtin(&self, family: LangFamily, name: &str) -> bool {
        crate::builtins::is_builtin(family, name)
            && !match family {
                LangFamily::CStyle => self.family_declares(family, name),
                // Asked the way the table is: a command name has no letter case.
                LangFamily::Powershell => {
                    self.symbol_index_contains(&Self::powershell_function_key(name))
                }
                _ => false,
            }
    }

    /// The key a PowerShell function is indexed under besides its written name,
    /// for the reason [`Self::sql_routine_key`] has one.
    fn powershell_function_key(name: &str) -> String {
        format!("\0powershell\0{}", name.to_ascii_lowercase())
    }

    /// The key a SQL routine is indexed under besides its written name. SQL
    /// folds the case of a name, and a call may write its schema, so the folded
    /// spellings have keys of their own: a NUL marks them, so no name in any
    /// language is one.
    ///
    /// `None` is the name whatever its schema, `Some("")` a routine declared
    /// without a schema.
    fn sql_routine_key(schema: Option<&str>, name: &str) -> String {
        let name = name.to_ascii_lowercase();
        match schema {
            None => format!("\0sql\0{name}"),
            Some(schema) => format!("\0sql\0{}\0{name}", schema.to_ascii_lowercase()),
        }
    }

    /// Every extra index key of `sym`: none unless it is a PowerShell function or
    /// a SQL routine, whose names have no letter case, and none for a SQL
    /// trigger, which a call therefore never reaches. The one statement
    /// of them, read by the full index and by the delta updater, so the two cannot
    /// come to disagree about what a routine is filed under.
    pub(super) fn folded_routine_keys(ext: &Extraction, sym: &ExtractedSymbol) -> Vec<String> {
        if sym.kind != SymbolKind::Function {
            return Vec::new();
        }
        match LangFamily::from_lang(&ext.language) {
            LangFamily::Sql => {}
            LangFamily::Powershell => return vec![Self::powershell_function_key(&sym.name)],
            _ => return Vec::new(),
        }
        let written = ext
            .sql_routine_schemas
            .binary_search_by_key(&sym.span.start_byte, |entry| entry.start_byte)
            .ok()
            .map(|at| &ext.sql_routine_schemas[at]);
        if written.is_some_and(|entry| entry.is_trigger) {
            return Vec::new();
        }
        let schema = written.map_or("", |entry| entry.schema.as_str());
        vec![
            Self::sql_routine_key(None, Self::sql_unquoted(&sym.name)),
            Self::sql_routine_key(Some(schema), Self::sql_unquoted(&sym.name)),
        ]
    }

    /// The index key a call binds through in a family whose routine names have no
    /// letter case, SQL and PowerShell; `None` in any other.
    pub(super) fn folded_call_key(
        &self,
        family: LangFamily,
        callee: &str,
        receiver: Option<&str>,
    ) -> Option<String> {
        match family {
            LangFamily::Sql => self.sql_call_key(callee, receiver),
            LangFamily::Powershell if receiver.is_none() => {
                Some(Self::powershell_function_key(callee))
            }
            _ => None,
        }
    }

    /// The index key a SQL call binds through: always a folded one, because a
    /// routine found by its exact spelling would hide a namesake that differs
    /// from it only in letter case. `None` is a call no repository routine can
    /// answer.
    ///
    /// A bare call names a routine in any schema: the search path is not in the
    /// source. A call that writes a schema names the routine declared in that
    /// one; only when no declaration states that schema may it be one declared
    /// without any, and never for a schema the database owns
    /// (`pg_catalog.lower`). A routine declared in another schema is not
    /// offered at all.
    fn sql_call_key(&self, callee: &str, receiver: Option<&str>) -> Option<String> {
        let bare = Self::sql_unquoted(callee);
        let Some(receiver) = receiver else {
            return Some(Self::sql_routine_key(None, bare));
        };
        let schema = Self::sql_unquoted(receiver.rsplit('.').next().unwrap_or(receiver));
        let stated = Self::sql_routine_key(Some(schema), bare);
        if self.symbol_index_contains(&stated) {
            Some(stated)
        } else if schema.is_empty() || Self::is_sql_system_schema(schema) {
            None
        } else {
            Some(Self::sql_routine_key(Some(""), bare))
        }
    }

    fn sql_unquoted(name: &str) -> &str {
        let name = name.trim();
        [('"', '"'), ('`', '`'), ('[', ']')]
            .iter()
            .find_map(|&(open, close)| name.strip_prefix(open)?.strip_suffix(close))
            .unwrap_or(name)
    }

    /// Schemas and packages a database ships, where a user's routine is not:
    /// PostgreSQL reserves `pg_` (its `pg_temp` holds the session's own), and
    /// Oracle's packages are `DBMS_` and `UTL_`.
    fn is_sql_system_schema(schema: &str) -> bool {
        let schema = schema.to_ascii_lowercase();
        matches!(
            schema.as_str(),
            "information_schema" | "sys" | "mysql" | "performance_schema"
        ) || schema.starts_with("dbms_")
            || schema.starts_with("utl_")
            || (schema.starts_with("pg_") && !schema.starts_with("pg_temp"))
    }

    /// Whether a declaration of `kind` can never be what a bare call in
    /// `family` names, so the global rung must not offer it.
    ///
    /// `Interface` is an interface or a type alias. In Rust a type alias is not
    /// a constructor (`type HWND = isize; HWND(0)` is E0423) and a trait is its
    /// own kind; a Python `type V = …` alias raises when called; a TypeScript
    /// interface or alias has no runtime value. So for these families an
    /// `Interface` namesake is never the callee — yet once type aliases became
    /// symbols, `HWND(ptr)` building the external `windows` crate's tuple
    /// struct bound to a framework's `pub type HWND = isize` at `UniqueGlobal`,
    /// thirteen fabricated callers on one corpus. Kotlin (`fun interface`
    /// SAM conversions) and Java (`new Listener() { … }`) can name an interface
    /// in call position, so they keep the candidate.
    pub(super) fn never_a_call_target(family: LangFamily, kind: SymbolKind) -> bool {
        // A macro is invoked as `name!(..)`, which its own reference records;
        // `name()` is a function call, so a macro is never its target.
        kind == SymbolKind::Macro
            // A Swift property (or enum case) is a member its owner's receiver
            // names, and `name()` never reaches one through a bare spelling: the
            // bare-name rungs would otherwise bind any unique namesake in the
            // module, which is the unique-global defect (ft-0e6cc90f) on the
            // property surface. A typed or implicit `self` receiver reaches it
            // through `type_methods`, which this does not touch.
            || Self::is_swift_member_property(family, kind)
            // A Kotlin property is the same shape: a member its owner's
            // receiver names. `val size` beside a call `size()` is not an edge
            // (ft-4617a335), and a Kotlin enum entry is never called bare.
            || Self::is_kotlin_member_property(family, kind)
            // Struct/class/interface fields in Rust, Go, JS/TS, and Python are
            // accessed through a receiver (`type_fields`), never by a bare
            // function call.
            || (kind == SymbolKind::Field
                && matches!(
                    family,
                    LangFamily::Rust | LangFamily::Go | LangFamily::JsTs | LangFamily::Python
                ))
            || (kind == SymbolKind::Interface
                && matches!(
                    family,
                    LangFamily::Rust | LangFamily::Python | LangFamily::JsTs
                ))
            // SQL tables, views, types (`Struct`) and schemas (`Module`) are
            // never invoked as routines; only `Function` (functions and
            // procedures; a trigger has no key a call looks up) can be called.
            || (family == LangFamily::Sql && kind != SymbolKind::Function)
    }

    /// Whether a symbol of `kind` in `family` is a member the language reaches
    /// only through a receiver: a Swift stored or computed property, or an enum
    /// case (the two share `Field`).
    pub(super) fn is_swift_member_property(family: LangFamily, kind: SymbolKind) -> bool {
        family == LangFamily::Swift && kind == SymbolKind::Field
    }

    /// Whether a symbol of `kind` in `family` is a Kotlin member or top-level
    /// property (or enum entry, which shares `Field`): reached through a
    /// receiver or a `Type.NAME` reference, never by calling its bare name.
    pub(super) fn is_kotlin_member_property(family: LangFamily, kind: SymbolKind) -> bool {
        family == LangFamily::Kotlin && kind == SymbolKind::Field
    }

    /// Swift use edges whose target is not the identity of a symbol the target
    /// file declares — `source -> x` where `x` is a bare member spelling.
    ///
    /// The invariant every use edge must keep: its target names a declaration.
    /// `qualified_for` answers a bare spelling only when the file declares it
    /// once, so a rung that passes the spelling instead of the declaration's own
    /// identity emits a dangling edge exactly when a second type reuses the name.
    /// Checked by `resolve_all` in debug builds and by the resolve tests through
    /// [`Self::dangling_targets`].
    pub(super) fn dangling_swift_targets(&self, edges: &[ResolvedEdge]) -> Vec<String> {
        edges
            .iter()
            .filter(|edge| {
                matches!(
                    edge.edge_kind,
                    EdgeKind::Calls
                        | EdgeKind::References
                        | EdgeKind::Extends
                        | EdgeKind::Implements
                ) && edge.target_file.ends_with(".swift")
            })
            .filter(|edge| {
                !self
                    .symbol_index_get(&edge.target_symbol)
                    .is_some_and(|hits| {
                        hits.iter().any(|&(pid, _, _, sym_id)| {
                            self.resolve_path(pid) == edge.target_file
                                && self.resolve_str(sym_id) == edge.target_symbol
                        })
                    })
            })
            .map(|edge| format!("{} -> {}", edge.source_symbol, edge.target_symbol))
            .collect()
    }

    /// The edges of `result` that [`Self::dangling_swift_targets`] rejects, for
    /// tests that assert the invariant on a resolution's output.
    pub fn dangling_targets(&self, result: &ResolutionResult) -> Vec<String> {
        self.dangling_swift_targets(&result.edges)
    }

    pub(super) fn parent_dir_cow(current_file: &str) -> Cow<'_, str> {
        if !current_file.contains('\\')
            && !current_file.starts_with('/')
            && !current_file.ends_with('/')
            && !current_file.contains("//")
        {
            let dir = current_file
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .unwrap_or(".");
            return Cow::Borrowed(dir);
        }
        Cow::Owned(Self::parent_dir(current_file))
    }

    pub(super) fn parent_dir(current_file: &str) -> String {
        // `Path` splits on `/` only on Unix, so `a\b.go` would have no parent
        // (`.`). A repo-relative path may be spelled with either separator, and
        // the answer is always `/`-separated.
        let normalized = current_file.replace('\\', "/");
        Path::new(&normalized)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ".".to_string())
    }

    /// The directories [`Self::mark_go_dirs_incomplete`] was given for this index.
    ///
    /// A build that updates a stored index compares them with the disk as it is
    /// now, and indexes in full when they differ.
    pub fn go_dirs_incomplete_on_disk(&self) -> &BTreeSet<String> {
        &self.go_dirs_incomplete_on_disk
    }

    /// Mark Go package directories whose files on disk the index does not
    /// fully hold, so the unexported-selector rung abstains there.
    ///
    /// The extractions can vouch for the files they are; they cannot say that
    /// no other `.go` file shares their directory — a gitignored generated
    /// file is compiled into the package and read by nobody. The builder
    /// supplies that fact from disk (`devmap_extract::go_dirs_with_unindexed_files`).
    /// Call it **after** [`Self::index_extractions`], which resets the set.
    pub fn mark_go_dirs_incomplete(&mut self, dirs: impl IntoIterator<Item = String>) {
        let dirs: Vec<String> = dirs.into_iter().collect();
        self.go_dirs_incomplete_on_disk.extend(dirs.iter().cloned());
        self.go_package_dirs_unvouched.extend(dirs);
        if self.fingerprints_built {
            self.go_package_dirs_unvouched
                .write_fingerprints(&mut self.bucket_fingerprints);
        }
    }

    /// `Some` when the last [`Self::index_extractions`] stopped expanding glob
    /// re-exports at `REEXPORT_GLOB_MAX_HOPS`, so every `reexport_chains`
    /// answer derived from it — and every edge resolved through one — rests on
    /// a partial map. `None` means the expansion ran to its fixpoint.
    pub fn reexport_glob_cutoff(&self) -> Option<ReexportGlobCutoff> {
        *self.reexport_glob_cutoff.get()
    }

    pub(super) fn go_name_is_unexported(name: &str) -> bool {
        !name.is_empty() && !Self::go_name_is_exported(name)
    }

    pub(super) fn go_name_is_exported(name: &str) -> bool {
        name.rsplit('.')
            .next()
            .unwrap_or(name)
            .chars()
            .next()
            .is_some_and(|ch| ch.is_uppercase())
    }

    /// Unexported Go names are package-private. Unique-global must not bind
    /// `segment` in `api/gateway.go` to `adkeval.HallucinationsEvaluator.segment`.
    pub(super) fn go_symbol_visible_from(source_file: &str, target_file: &str, name: &str) -> bool {
        Self::go_name_is_exported(name)
            || Self::parent_dir(source_file) == Self::parent_dir(target_file)
    }

    /// Bind a name a route registration wrote — its handler, or a piece of its
    /// middleware — to the declaration it names.
    ///
    /// The one ladder for both, so a handler and a middleware written the same
    /// way bind the same way: a single same-file declaration, then this file's
    /// import binding, then a single same-family declaration anywhere (a Go
    /// one only if it is visible from here). `Err` carries how many
    /// same-family candidates the last rung saw, so ambiguity (2) and absence
    /// (0) stay distinguishable in the ledger.
    ///
    /// `qualifier` is the binding a qualified reference went through —
    /// `middleware` in `middleware.Logger`. A qualified name is never a
    /// same-file or import-bound bare name, so those rungs are skipped, and the
    /// global rung admits only a declaration whose directory or file stem *is*
    /// the qualifier: Go names a package after its directory and a namespace
    /// import after its module. Without that narrowing, chi's
    /// `middleware.Logger` would bind to whichever one `Logger` the repository
    /// happens to declare.
    pub(super) fn bind_route_reference(
        &self,
        ext: &Extraction,
        family: LangFamily,
        name: &str,
        qualifier: Option<&str>,
    ) -> Result<(String, Resolution), usize> {
        let hits = self.symbol_index_get(name);
        if let Some(q) = qualifier {
            if let Some((target_f, _)) = self.import_bindings_get(&ext.file_path, q) {
                if let Some((resolved_file, resolved_sym)) = self.lookup_module_member_from(
                    family,
                    &ext.file_path,
                    super::rust_site_scope::Site::of(0),
                    target_f,
                    name,
                ) {
                    if family != LangFamily::CStyle
                        || self.candidate_is_visible_from(
                            family,
                            &ext.file_path,
                            &resolved_file,
                            &resolved_sym,
                        )
                    {
                        return Ok((
                            resolved_file.clone(),
                            Resolution::ImportScoped {
                                target_symbol: resolved_sym,
                                target_file: resolved_file,
                                imported_from: q.to_string(),
                            },
                        ));
                    }
                }
            }
            if family == LangFamily::Python && q.contains('.') {
                if let Some((resolved_file, resolved_sym)) =
                    self.python_module_path_member(ext, None, None, q, name)
                {
                    return Ok((
                        resolved_file.clone(),
                        Resolution::ImportScoped {
                            target_symbol: resolved_sym,
                            target_file: resolved_file,
                            imported_from: q.to_string(),
                        },
                    ));
                }
            }
        } else {
            if let Some(hits) = hits {
                let mut same_file = hits
                    .iter()
                    .filter(|&&(pid, ..)| self.resolve_path(pid) == ext.file_path);
                if let (Some(&(target_pid, ..)), None) = (same_file.next(), same_file.next()) {
                    let target_f = self.resolve_path(target_pid);
                    return Ok((
                        target_f.to_string(),
                        Resolution::SameFile {
                            target_symbol: name.to_string(),
                            target_file: target_f.to_string(),
                        },
                    ));
                }
            }
            if let Some((target_f, target_symbol)) = self.import_bindings_get(&ext.file_path, name)
            {
                let target_identity = self.qualified_for(target_f, target_symbol);
                if family != LangFamily::CStyle
                    || self.candidate_is_visible_from(
                        family,
                        &ext.file_path,
                        target_f,
                        &target_identity,
                    )
                {
                    return Ok((
                        target_f.to_string(),
                        Resolution::ImportScoped {
                            target_symbol: target_symbol.to_string(),
                            target_file: target_f.to_string(),
                            imported_from: name.to_string(),
                        },
                    ));
                }
            }
            // A Python route whose handler was written through an imported
            // module (e.g. Django `from . import views; path("x/", views.x)`)
            // can arrive without a qualifier when synthetic or when the
            // qualifier could not be read from references. Check unambiguous
            // members of modules imported by this file before falling through
            // to the global rung (which abstains cross-file for Python).
            if family == LangFamily::Python {
                if let Some(bindings) = self.import_bindings_file(&ext.file_path) {
                    let mut found: Option<(String, String, String)> = None;
                    let mut ambiguous = false;
                    for (&local_id, &(target_pid, _)) in bindings {
                        let target_f = self.resolve_path(target_pid);
                        if target_f == ext.file_path {
                            continue;
                        }
                        let local = self.resolve_str(local_id);
                        if let Some((resolved_file, resolved_sym)) = self.lookup_module_member_from(
                            family,
                            &ext.file_path,
                            super::rust_site_scope::Site::of(0),
                            target_f,
                            name,
                        ) {
                            match &mut found {
                                None => {
                                    found = Some((resolved_file, resolved_sym, local.to_string()));
                                }
                                Some((prev_file, prev_sym, prev_local))
                                    if *prev_file == resolved_file && *prev_sym == resolved_sym =>
                                {
                                    if local < prev_local.as_str() {
                                        *prev_local = local.to_string();
                                    }
                                }
                                Some(_) => {
                                    ambiguous = true;
                                    break;
                                }
                            }
                        }
                    }
                    if !ambiguous {
                        if let Some((resolved_file, resolved_sym, imported_from)) = found {
                            return Ok((
                                resolved_file.clone(),
                                Resolution::ImportScoped {
                                    target_symbol: resolved_sym,
                                    target_file: resolved_file,
                                    imported_from,
                                },
                            ));
                        }
                    }
                }
            }
        }
        let Some(hits) = hits else {
            return Err(0);
        };
        let family_hits: Vec<&str> = hits
            .iter()
            .filter_map(|&(pid, _, candidate_family, sym_id)| {
                let path = self.resolve_path(pid);
                let identity = self.resolve_str(sym_id);
                (family.admits(candidate_family)
                    && (candidate_family != LangFamily::Go
                        || Self::go_symbol_visible_from(&ext.file_path, path, name))
                    && (candidate_family != LangFamily::CStyle
                        || self.candidate_is_visible_from(family, &ext.file_path, path, identity))
                    && !self.unique_global_is_out_of_scope(
                        ext,
                        family,
                        None,
                        path,
                        identity,
                        qualifier.is_none(),
                    )
                    && qualifier.is_none_or(|qualifier| {
                        let dir = Self::parent_dir(path);
                        let stem = path
                            .rsplit('/')
                            .next()
                            .and_then(|file| file.split('.').next())
                            .unwrap_or_default();
                        dir.rsplit('/').next() == Some(qualifier) || stem == qualifier
                    }))
                .then_some(path)
            })
            .collect();
        match family_hits.as_slice() {
            [target_f] => Ok((
                (*target_f).to_string(),
                Resolution::UniqueGlobal {
                    target_symbol: name.to_string(),
                    target_file: (*target_f).to_string(),
                    family,
                },
            )),
            many => Err(many.len()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_has_implicit_this_checks_expected_languages() {
        assert!(Resolver::family_has_implicit_this(LangFamily::Kotlin));
        assert!(Resolver::family_has_implicit_this(LangFamily::Java));
        assert!(Resolver::family_has_implicit_this(LangFamily::Swift));
        assert!(Resolver::family_has_implicit_this(LangFamily::Ruby));
        assert!(Resolver::family_has_implicit_this(LangFamily::Scala));
        assert!(Resolver::family_has_implicit_this(LangFamily::CSharp));
        assert!(Resolver::family_has_implicit_this(LangFamily::CStyle));
        assert!(Resolver::family_has_implicit_this(LangFamily::Dart));

        assert!(!Resolver::family_has_implicit_this(LangFamily::Python));
        assert!(!Resolver::family_has_implicit_this(LangFamily::Go));
        assert!(!Resolver::family_has_implicit_this(LangFamily::Rust));
        assert!(!Resolver::family_has_implicit_this(LangFamily::JsTs));
        assert!(!Resolver::family_has_implicit_this(LangFamily::Shell));
    }

    #[test]
    fn has_external_supertype_detects_unindexed_base() {
        let mut resolver = Resolver::new();
        let pid = resolver.interner.intern_path("src/Service.kt");
        let child = resolver
            .interner
            .intern_str("src/Service.kt::PollService.label");
        let parent = resolver.interner.intern_str("src/Service.kt::PollService");
        resolver.symbol_parents.insert((pid, child), parent);
        resolver.supertypes.insert(
            (LangFamily::Kotlin, "PollService".to_string()),
            BTreeSet::from(["Service".to_string()]),
        );
        assert!(resolver.has_external_supertype(
            "src/Service.kt",
            LangFamily::Kotlin,
            Some("src/Service.kt::PollService.label"),
        ));
    }

    #[test]
    fn has_external_supertype_returns_false_for_indexed_base() {
        let mut resolver = Resolver::new();
        let pid = resolver.interner.intern_path("src/Service.kt");
        let child = resolver
            .interner
            .intern_str("src/Service.kt::PollService.label");
        let parent = resolver.interner.intern_str("src/Service.kt::PollService");
        resolver.symbol_parents.insert((pid, child), parent);
        resolver.supertypes.insert(
            (LangFamily::Kotlin, "PollService".to_string()),
            BTreeSet::from(["BaseService".to_string()]),
        );
        let base_name = resolver.interner.intern_str("BaseService");
        let base_pid = resolver.interner.intern_path("src/Base.kt");
        let base_qname = resolver.interner.intern_str("src/Base.kt::BaseService");
        resolver.symbol_index.insert(
            base_name,
            vec![(base_pid, SymbolKind::Class, LangFamily::Kotlin, base_qname)],
        );
        assert!(!resolver.has_external_supertype(
            "src/Service.kt",
            LangFamily::Kotlin,
            Some("src/Service.kt::PollService.label"),
        ));
    }

    #[test]
    fn has_external_supertype_walks_deep_hierarchy() {
        let mut resolver = Resolver::new();
        let pid = resolver.interner.intern_path("src/A.kt");
        let child = resolver.interner.intern_str("src/A.kt::ClassA.m");
        let parent = resolver.interner.intern_str("src/A.kt::ClassA");
        resolver.symbol_parents.insert((pid, child), parent);
        // A -> B -> C -> D -> ExternalBase
        resolver.supertypes.insert(
            (LangFamily::Kotlin, "ClassA".to_string()),
            BTreeSet::from(["ClassB".to_string()]),
        );
        resolver.supertypes.insert(
            (LangFamily::Kotlin, "ClassB".to_string()),
            BTreeSet::from(["ClassC".to_string()]),
        );
        resolver.supertypes.insert(
            (LangFamily::Kotlin, "ClassC".to_string()),
            BTreeSet::from(["ClassD".to_string()]),
        );
        resolver.supertypes.insert(
            (LangFamily::Kotlin, "ClassD".to_string()),
            BTreeSet::from(["ExternalBase".to_string()]),
        );

        let lib_pid = resolver.interner.intern_path("src/Lib.kt");
        for name in ["ClassB", "ClassC", "ClassD"] {
            let nid = resolver.interner.intern_str(name);
            let qid = resolver.interner.intern_str(&format!("src/Lib.kt::{name}"));
            resolver.symbol_index.insert(
                nid,
                vec![(lib_pid, SymbolKind::Class, LangFamily::Kotlin, qid)],
            );
        }

        assert!(resolver.has_external_supertype(
            "src/A.kt",
            LangFamily::Kotlin,
            Some("src/A.kt::ClassA.m"),
        ));
    }

    #[test]
    fn has_external_supertype_handles_cycles_without_overflow() {
        let mut resolver = Resolver::new();
        let pid = resolver.interner.intern_path("src/A.kt");
        let child = resolver.interner.intern_str("src/A.kt::ClassA.m");
        let parent = resolver.interner.intern_str("src/A.kt::ClassA");
        resolver.symbol_parents.insert((pid, child), parent);
        // Circular: A -> B -> C -> A
        resolver.supertypes.insert(
            (LangFamily::Kotlin, "ClassA".to_string()),
            BTreeSet::from(["ClassB".to_string()]),
        );
        resolver.supertypes.insert(
            (LangFamily::Kotlin, "ClassB".to_string()),
            BTreeSet::from(["ClassC".to_string()]),
        );
        resolver.supertypes.insert(
            (LangFamily::Kotlin, "ClassC".to_string()),
            BTreeSet::from(["ClassA".to_string()]),
        );

        let lib_pid = resolver.interner.intern_path("src/Lib.kt");
        for name in ["ClassA", "ClassB", "ClassC"] {
            let nid = resolver.interner.intern_str(name);
            let qid = resolver.interner.intern_str(&format!("src/Lib.kt::{name}"));
            resolver.symbol_index.insert(
                nid,
                vec![(lib_pid, SymbolKind::Class, LangFamily::Kotlin, qid)],
            );
        }

        assert!(!resolver.has_external_supertype(
            "src/A.kt",
            LangFamily::Kotlin,
            Some("src/A.kt::ClassA.m"),
        ));
    }
}

#[cfg(test)]
mod unexported_and_candidate_cache_tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    fn hash_of<T: Hash + ?Sized>(value: &T) -> u64 {
        let mut h = DefaultHasher::new();
        value.hash(&mut h);
        h.finish()
    }

    #[test]
    fn candidate_key_eq_hash_and_borrowed_lookup() {
        let base_ref = CandidateKeyRef {
            family: LangFamily::Rust,
            caller_in_type: false,
            name: "alpha",
            view: CandidateViewRef::RustCrateSet(Some(0)),
        };
        let base_key = base_ref.to_owned();
        let base_dyn: &dyn CandidateKeyLike = &base_key;
        let ref_dyn: &dyn CandidateKeyLike = &base_ref;
        assert!(base_dyn == ref_dyn);
        assert!(ref_dyn == base_dyn);
        assert_eq!(hash_of(&base_key), hash_of(ref_dyn));
        assert_ne!(hash_of(&base_key), hash_of(&()));

        let diff_family = CandidateKeyRef {
            family: LangFamily::Go,
            ..base_ref
        };
        let diff_caller = CandidateKeyRef {
            caller_in_type: true,
            ..base_ref
        };
        let diff_name = CandidateKeyRef {
            name: "beta",
            ..base_ref
        };
        let diff_view_id = CandidateKeyRef {
            view: CandidateViewRef::RustCrateSet(Some(1)),
            ..base_ref
        };
        let diff_view_path = CandidateKeyRef {
            view: CandidateViewRef::Path("src/a.rs"),
            ..base_ref
        };
        let diff_view_global = CandidateKeyRef {
            view: CandidateViewRef::Global,
            ..base_ref
        };

        for other in [
            diff_family,
            diff_caller,
            diff_name,
            diff_view_id,
            diff_view_path,
            diff_view_global,
        ] {
            let other_key = other.to_owned();
            let other_dyn: &dyn CandidateKeyLike = &other;
            assert!(base_dyn != other_dyn);
            assert!(other_dyn != base_dyn);
            assert_ne!(hash_of(&base_key), hash_of(&other_key));
            assert_ne!(hash_of(ref_dyn), hash_of(other_dyn));
        }

        let mut map: HashMap<CandidateKey, usize> = HashMap::new();
        map.insert(base_key, 1);
        map.insert(diff_family.to_owned(), 2);
        map.insert(diff_caller.to_owned(), 3);
        map.insert(diff_name.to_owned(), 4);
        map.insert(diff_view_id.to_owned(), 5);
        map.insert(diff_view_path.to_owned(), 6);
        map.insert(diff_view_global.to_owned(), 7);
        assert_eq!(map.get(&base_ref as &dyn CandidateKeyLike), Some(&1));
        assert_eq!(map.get(&diff_family as &dyn CandidateKeyLike), Some(&2));
        assert_eq!(map.get(&diff_caller as &dyn CandidateKeyLike), Some(&3));
        assert_eq!(map.get(&diff_name as &dyn CandidateKeyLike), Some(&4));
        assert_eq!(map.get(&diff_view_id as &dyn CandidateKeyLike), Some(&5));
        assert_eq!(map.get(&diff_view_path as &dyn CandidateKeyLike), Some(&6));
        assert_eq!(
            map.get(&diff_view_global as &dyn CandidateKeyLike),
            Some(&7)
        );
    }

    #[test]
    fn parent_dir_cow_preserves_borrowed_fast_path_and_owned_edge_cases() {
        let normal = Resolver::parent_dir_cow("pkg/sub/file.go");
        assert!(matches!(normal, Cow::Borrowed("pkg/sub")));

        let root_file = Resolver::parent_dir_cow("file.go");
        assert!(matches!(root_file, Cow::Borrowed(".")));

        let backslash = Resolver::parent_dir_cow("pkg\\sub\\file.go");
        assert!(matches!(backslash, Cow::Owned(ref s) if s == "pkg/sub"));

        let leading_slash = Resolver::parent_dir_cow("/pkg/file.go");
        assert!(matches!(leading_slash, Cow::Owned(ref s) if s == "/pkg"));

        let trailing_slash = Resolver::parent_dir_cow("pkg/sub/");
        assert!(matches!(trailing_slash, Cow::Owned(ref s) if s == "pkg"));

        let double_slash = Resolver::parent_dir_cow("pkg//file.go");
        assert!(matches!(double_slash, Cow::Owned(ref s) if s == "pkg"));
    }

    #[cfg(feature = "parse")]
    mod parse_tests {
        use super::*;
        use crate::resolver::{ChunkFileOutput, ResolutionChunkSink, SeamIndexState};
        use crate::{LimitPolicy, ResolutionLimits};
        use devmap_extract::extract_file;

        #[test]
        fn file_resolution_weight_counts_symbols_calls_and_references() {
            let ext = extract_file(
                "src/a.rs",
                "pub fn f(x: Foo) -> i32 { g(x) + h() }\npub fn g(_: Foo) -> i32 { 1 }\n",
            );
            let expected = ext.symbols.len() + ext.calls.len() + ext.references.len();
            assert!(expected > 1);
            assert_eq!(
                super::super::resolve_all::file_resolution_weight(&ext),
                expected
            );
        }

        fn expected_names_with_unexported(resolver: &Resolver) -> BTreeSet<String> {
            let unexported = resolver.unexported_symbols.as_untracked();
            resolver
                .symbol_index
                .as_untracked()
                .iter()
                .filter_map(|(name, hits)| {
                    let any_hidden = hits
                        .iter()
                        .any(|(path, _, _, identity)| unexported.contains(&(*path, *identity)));
                    any_hidden.then(|| resolver.resolve_str(*name).to_string())
                })
                .collect()
        }

        fn actual_names_with_unexported(resolver: &Resolver) -> BTreeSet<String> {
            resolver
                .names_with_unexported
                .iter()
                .map(|name| resolver.resolve_str(*name).to_string())
                .collect()
        }

        #[test]
        fn names_with_unexported_matches_full_delta_and_snapshot() {
            let manifests = devmap_extract::ProjectManifests::default();
            let initial_a = extract_file(
                "src/a.ts",
                "export function flipToPriv() { return 1; }\n\
             function flipToPub() { return 2; }\n\
             function sharedName() { return 3; }\n\
             export function alwaysPub() { return flipToPub() + sharedName(); }\n",
            );
            let initial_b = extract_file(
                "src/b.ts",
                "function sharedName() { return 4; }\n\
             export function callerB() { return flipToPriv() + alwaysPub() + sharedName(); }\n",
            );
            let initial_rs = extract_file(
                "src/lib.rs",
                "fn rust_priv() -> i32 { 1 }\n\
             pub fn rust_pub() -> i32 { rust_priv() }\n",
            );
            let initial = vec![initial_a.clone(), initial_b.clone(), initial_rs.clone()];

            let mut resolver = Resolver::new();
            resolver.index_project_manifests(&manifests);
            resolver.index_extractions(&initial);

            assert_eq!(
            actual_names_with_unexported(&resolver),
            expected_names_with_unexported(&resolver),
            "full index names_with_unexported must match exact symbol_index/unexported_symbols scan"
        );
            assert!(actual_names_with_unexported(&resolver).contains("flipToPub"));
            assert!(actual_names_with_unexported(&resolver).contains("sharedName"));
            assert!(actual_names_with_unexported(&resolver).contains("rust_priv"));
            assert!(!actual_names_with_unexported(&resolver).contains("flipToPriv"));
            assert!(!actual_names_with_unexported(&resolver).contains("alwaysPub"));
            assert!(!actual_names_with_unexported(&resolver).contains("rust_pub"));

            // Snapshot round-trip rehydrates `names_with_unexported`.
            let snap = resolver.to_snapshot_bytes().expect("snapshot");
            let mut reloaded =
                Resolver::from_snapshot_bytes(&snap, &manifests).expect("reload snapshot");
            assert_eq!(
                actual_names_with_unexported(&reloaded),
                expected_names_with_unexported(&reloaded),
                "rehydrated snapshot names_with_unexported must match full index"
            );

            // Delta edit: flip `flipToPriv` -> unexported, `flipToPub` -> exported,
            // and `sharedName` in `a.ts` -> exported (while `b.ts` keeps it unexported).
            let updated_a = extract_file(
                "src/a.ts",
                "function flipToPriv() { return 1; }\n\
             export function flipToPub() { return 2; }\n\
             export function sharedName() { return 3; }\n\
             export function alwaysPub() { return flipToPub() + sharedName(); }\n",
            );
            let outcome = reloaded.update_extractions_delta(
                std::slice::from_ref(&updated_a),
                std::slice::from_ref(&initial_a),
                &[],
            );
            assert!(
                matches!(outcome, DeltaIndexOutcome::Applied { .. }),
                "expected delta apply, got {outcome:?}"
            );

            let mut cold = Resolver::new();
            cold.index_project_manifests(&manifests);
            cold.index_extractions(&[updated_a, initial_b, initial_rs]);

            assert_eq!(
                actual_names_with_unexported(&reloaded),
                actual_names_with_unexported(&cold),
                "delta names_with_unexported must match cold full index"
            );
            assert!(actual_names_with_unexported(&reloaded).contains("flipToPriv"));
            assert!(!actual_names_with_unexported(&reloaded).contains("flipToPub"));
            assert!(
                actual_names_with_unexported(&reloaded).contains("sharedName"),
                "sharedName remains unexported in src/b.ts"
            );
        }

        struct RecordingSink {
            file_order: Vec<String>,
            edges: Vec<ResolvedEdge>,
            unresolved: Vec<UnresolvedReference>,
            deps: BTreeMap<String, Vec<u64>>,
        }

        impl RecordingSink {
            fn new() -> Self {
                Self {
                    file_order: Vec::new(),
                    edges: Vec::new(),
                    unresolved: Vec::new(),
                    deps: BTreeMap::new(),
                }
            }
        }

        impl ResolutionChunkSink for RecordingSink {
            fn reset_for_retry(&mut self) -> Result<(), String> {
                self.file_order.clear();
                self.edges.clear();
                self.unresolved.clear();
                self.deps.clear();
                Ok(())
            }

            fn accept_chunk(&mut self, chunk: Vec<ChunkFileOutput<'_>>) -> Result<(), String> {
                for item in chunk {
                    self.file_order.push(item.file_path.to_string());
                    self.deps.insert(
                        item.file_path.to_string(),
                        item.index_deps.iter().map(|(b, _)| *b).collect(),
                    );
                    self.edges.extend(item.edges);
                    self.unresolved.extend(item.unresolved);
                }
                Ok(())
            }
        }

        #[test]
        fn streamed_chunk_resolution_matches_serial_candidates_order_and_budget() {
            // Build 16 files with heterogeneous sizes (to exercise LPT reordering
            // within chunks) across 4 chunks of 4 files (to exercise overlapped
            // next-chunk loading) with shared exported, ambiguous, and unexported
            // symbols.
            let mut exts = Vec::new();
            exts.push(extract_file(
                "src/defs_a.ts",
                "export function uniqueHelper() { return 1; }\n\
             export function ambigHelper() { return 2; }\n\
             function secretHelper() { return 3; }\n\
             export function useSecret() { return secretHelper(); }\n",
            ));
            exts.push(extract_file(
                "src/defs_b.ts",
                "export function ambigHelper() { return 4; }\n\
             function secretHelper() { return 5; }\n\
             export function useSecretB() { return secretHelper(); }\n",
            ));
            for i in 0..14 {
                // Alternate tiny and large files so LPT visibly reorders every chunk.
                let body = if i % 3 == 0 {
                    let mut s = String::new();
                    for j in 0..20 {
                        s.push_str(&format!(
                        "export function big_{i}_{j}() {{ return uniqueHelper() + ambigHelper() + secretHelper(); }}\n"
                    ));
                    }
                    s
                } else {
                    format!(
                    "export function small_{i}() {{ return uniqueHelper() + ambigHelper() + secretHelper(); }}\n"
                )
                };
                exts.push(extract_file(&format!("src/caller_{i:02}.ts"), &body));
            }

            let mut resolver = Resolver::new();
            resolver.index_extractions(&exts);
            let mut seam_state = SeamIndexState::default();
            for ext in &exts {
                seam_state.insert_file(ext);
            }

            let limits = ResolutionLimits::default();
            let serial_pool = rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .expect("1-thread pool");
            let serial = serial_pool
                .install(|| {
                    resolver.resolve_all_with_limits_reusing(&exts, limits, BTreeMap::new())
                })
                .expect("serial resolve");

            let parallel_pool = rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .expect("4-thread pool");
            let reused = BTreeMap::new();
            let mut sink = RecordingSink::new();
            let summary = parallel_pool
                .install(|| {
                    resolver.resolve_all_streaming_from_chunks_with_limits_reusing(
                        exts.len(),
                        &seam_state,
                        limits,
                        &reused,
                        4,
                        |start, count| Ok(exts[start..(start + count).min(exts.len())].to_vec()),
                        &mut sink,
                    )
                })
                .expect("parallel streamed resolve");

            let budget_tuple =
                |b: ResolutionBudgetUsage| (b.visits, b.retained_bytes, b.evidence_bytes);
            let assert_edges_eq = |actual: &[ResolvedEdge], expected: &[ResolvedEdge]| {
                assert_eq!(actual.len(), expected.len(), "edge count mismatch");
                for (a, e) in actual.iter().zip(expected.iter()) {
                    assert_eq!(
                        (
                            a.source_file.as_str(),
                            a.source_symbol.as_str(),
                            a.target_file.as_str(),
                            a.target_symbol.as_str(),
                            a.edge_kind,
                            a.resolution.as_ref(),
                            a.confidence.0.to_bits(),
                        ),
                        (
                            e.source_file.as_str(),
                            e.source_symbol.as_str(),
                            e.target_file.as_str(),
                            e.target_symbol.as_str(),
                            e.edge_kind,
                            e.resolution.as_ref(),
                            e.confidence.0.to_bits(),
                        )
                    );
                }
            };

            let expected_order: Vec<String> = exts.iter().map(|e| e.file_path.clone()).collect();
            assert_eq!(
            sink.file_order, expected_order,
            "LPT chunk execution must restore original chunk output order before sink.accept_chunk"
        );
            assert_eq!(
                budget_tuple(summary.budget),
                budget_tuple(serial.budget),
                "multi-threaded GlobalCandidateCache budget must match serial exactly"
            );
            assert_eq!(
                sink.deps, serial.file_index_deps,
                "recorded dependency buckets must match serial exactly"
            );
            assert_eq!(
                summary.chunks_processed,
                exts.len().div_ceil(4),
                "chunks_processed must count every streamed chunk"
            );
            let parallel_result = summary.finalize(sink.edges, sink.unresolved);
            assert_edges_eq(&parallel_result.edges, &serial.result.edges);
            assert_eq!(parallel_result.unresolved, serial.result.unresolved);

            // Verify deterministic Degrade fallback when candidate_visits cap is hit.
            let tight_limits = ResolutionLimits {
                candidate_visits: 2,
                on_exceed: LimitPolicy::Degrade,
                ..ResolutionLimits::default()
            };
            let serial_degraded = serial_pool
                .install(|| {
                    resolver.resolve_all_with_limits_reusing(&exts, tight_limits, BTreeMap::new())
                })
                .expect("serial degrade");
            let mut degraded_sink = RecordingSink::new();
            let degraded_summary = parallel_pool
                .install(|| {
                    resolver.resolve_all_streaming_from_chunks_with_limits_reusing(
                        exts.len(),
                        &seam_state,
                        tight_limits,
                        &reused,
                        4,
                        |start, count| Ok(exts[start..(start + count).min(exts.len())].to_vec()),
                        &mut degraded_sink,
                    )
                })
                .expect("parallel degrade");
            assert!(degraded_summary.has_budget_gaps);
            assert_eq!(degraded_summary.chunks_processed, exts.len().div_ceil(4));
            assert_eq!(degraded_sink.file_order, expected_order);
            assert_eq!(
                budget_tuple(degraded_summary.budget),
                budget_tuple(serial_degraded.budget)
            );
            let parallel_degraded =
                degraded_summary.finalize(degraded_sink.edges, degraded_sink.unresolved);
            assert_edges_eq(&parallel_degraded.edges, &serial_degraded.result.edges);
            assert_eq!(
                parallel_degraded.unresolved,
                serial_degraded.result.unresolved
            );
        }

        #[test]
        fn rust_crate_set_id_shares_unexported_cache_within_crate_and_isolates_across_crates() {
            let rust_crates = [("crates/a", "crate_a"), ("crates/b", "crate_b")]
                .into_iter()
                .map(|(dir, name)| {
                    let toml = format!("[package]\nname = \"{name}\"\n");
                    devmap_extract::gomod::parse_cargo_manifest(dir, &toml)
                        .unwrap()
                        .package
                        .unwrap()
                })
                .collect();
            let manifests = devmap_extract::ProjectManifests {
                rust_crates,
                ..devmap_extract::ProjectManifests::default()
            };

            let exts = vec![
                extract_file(
                    "crates/a/src/lib.rs",
                    "mod m1;\nmod m2;\nfn shared_priv() -> i32 { 1 }\n",
                ),
                extract_file(
                    "crates/a/src/m1.rs",
                    "pub fn call_one() -> i32 { shared_priv() }\n",
                ),
                extract_file(
                    "crates/a/src/m2.rs",
                    "pub fn call_two() -> i32 { shared_priv() }\n",
                ),
                extract_file(
                    "crates/b/src/lib.rs",
                    "fn shared_priv() -> i32 { 2 }\npub fn call_b() -> i32 { shared_priv() }\n",
                ),
                extract_file(
                    "scripts/standalone.rs",
                    "fn standalone_fn() -> i32 { shared_priv() }\n",
                ),
            ];

            let mut resolver = Resolver::new();
            resolver.index_project_manifests(&manifests);
            resolver.index_extractions(&exts);

            let id_a1 = resolver
                .rust_module_graph
                .crate_set_id("crates/a/src/m1.rs");
            let id_a2 = resolver
                .rust_module_graph
                .crate_set_id("crates/a/src/m2.rs");
            let id_b = resolver
                .rust_module_graph
                .crate_set_id("crates/b/src/lib.rs");
            let id_unowned = resolver
                .rust_module_graph
                .crate_set_id("scripts/standalone.rs");
            assert!(id_a1.is_some());
            assert_eq!(id_a1, id_a2);
            assert!(id_b.is_some());
            assert_ne!(id_a1, id_b);
            assert_eq!(id_unowned, None);

            // Two callers in the same crate share one GlobalCandidateCache entry
            // for `shared_priv`, so `visits` is charged once (not once per file).
            let cache = RwLock::new(GlobalCandidateCache::default());
            let limits = ResolutionLimits::default();
            let c1 = resolver
                .global_candidates(
                    &cache,
                    "crates/a/src/m1.rs",
                    LangFamily::Rust,
                    "shared_priv",
                    false,
                    limits,
                )
                .expect("m1 lookup");
            let visits_after_first = cache.read().unwrap().visits;
            let c2 = resolver
                .global_candidates(
                    &cache,
                    "crates/a/src/m2.rs",
                    LangFamily::Rust,
                    "shared_priv",
                    false,
                    limits,
                )
                .expect("m2 lookup");
            assert_eq!(
                cache.read().unwrap().visits,
                visits_after_first,
                "second file in the same Rust crate must hit the shared RustCrateSet cache key"
            );
            assert!(Arc::ptr_eq(&c1, &c2));

            let cb = resolver
                .global_candidates(
                    &cache,
                    "crates/b/src/lib.rs",
                    LangFamily::Rust,
                    "shared_priv",
                    false,
                    limits,
                )
                .expect("crate b lookup");
            assert!(!Arc::ptr_eq(&c1, &cb));
            assert!(cache.read().unwrap().visits > visits_after_first);
        }

        #[test]
        fn global_candidates_go_and_ts_view_isolation() {
            let exts = vec![
                extract_file(
                    "pkg1/a.go",
                    "package pkg1\nfunc PubFn() {}\nfunc privFn() {}\n",
                ),
                extract_file("pkg2/b.go", "package pkg2\nfunc privFn() {}\n"),
                extract_file("src/x.ts", "function localOnly() { return 1; }\n"),
                extract_file(
                    "src/y.ts",
                    "export function caller() { return localOnly(); }\n",
                ),
            ];
            let mut resolver = Resolver::new();
            resolver.index_extractions(&exts);
            let cache = RwLock::new(GlobalCandidateCache::default());
            let limits = ResolutionLimits::default();

            // Exported Go name shares the Global view across directories.
            let pub1 = resolver
                .global_candidates(&cache, "pkg1/a.go", LangFamily::Go, "PubFn", false, limits)
                .expect("pkg1 PubFn");
            let pub2 = resolver
                .global_candidates(&cache, "pkg2/b.go", LangFamily::Go, "PubFn", false, limits)
                .expect("pkg2 PubFn");
            assert!(Arc::ptr_eq(&pub1, &pub2));

            // Unexported Go name is scoped by parent directory.
            let priv1 = resolver
                .global_candidates(&cache, "pkg1/a.go", LangFamily::Go, "privFn", false, limits)
                .expect("pkg1 privFn");
            let priv2 = resolver
                .global_candidates(&cache, "pkg2/b.go", LangFamily::Go, "privFn", false, limits)
                .expect("pkg2 privFn");
            assert!(!Arc::ptr_eq(&priv1, &priv2));
            assert_eq!(priv1.rows.len(), 1);
            assert_eq!(priv2.rows.len(), 1);
            assert_ne!(&*priv1.rows, &*priv2.rows);

            // Non-Go unexported name in the same directory must NOT share a directory view.
            let ts_x = resolver
                .global_candidates(
                    &cache,
                    "src/x.ts",
                    LangFamily::JsTs,
                    "localOnly",
                    false,
                    limits,
                )
                .expect("x.ts localOnly");
            let ts_y = resolver
                .global_candidates(
                    &cache,
                    "src/y.ts",
                    LangFamily::JsTs,
                    "localOnly",
                    false,
                    limits,
                )
                .expect("y.ts localOnly");
            assert!(!Arc::ptr_eq(&ts_x, &ts_y));
            assert_eq!(ts_x.rows.len(), 1);
            assert_eq!(ts_y.rows.len(), 0);
        }

        #[test]
        fn global_candidates_evidence_degrade_and_cstyle_collapse() {
            let exts = vec![
                extract_file("src/one.ts", "export function singleDecl() { return 1; }\n"),
                extract_file("src/two_a.ts", "export function twoDecls() { return 1; }\n"),
                extract_file("src/two_b.ts", "export function twoDecls() { return 2; }\n"),
                extract_file(
                    "src/three_a.ts",
                    "export function threeDecls() { return 1; }\n",
                ),
                extract_file(
                    "src/three_b.ts",
                    "export function threeDecls() { return 2; }\n",
                ),
                extract_file(
                    "src/three_c.ts",
                    "export function threeDecls() { return 3; }\n",
                ),
                extract_file(
                    "cpp/widget.hpp",
                    "inline int renderWidget() { return 1; }\n",
                ),
                extract_file("cpp/widget.cpp", "int renderWidget() { return 1; }\n"),
            ];
            let mut resolver = Resolver::new();
            resolver.index_extractions(&exts);

            // Strict mode: 1 decl charges 0 evidence; 2 and 3 decls charge > 0.
            let strict_limits = ResolutionLimits::default();
            let strict_cache = RwLock::new(GlobalCandidateCache::default());
            resolver
                .global_candidates(
                    &strict_cache,
                    "src/one.ts",
                    LangFamily::JsTs,
                    "singleDecl",
                    false,
                    strict_limits,
                )
                .expect("strict singleDecl");
            assert_eq!(strict_cache.read().unwrap().evidence_bytes, 0);

            resolver
                .global_candidates(
                    &strict_cache,
                    "src/two_a.ts",
                    LangFamily::JsTs,
                    "twoDecls",
                    false,
                    strict_limits,
                )
                .expect("strict twoDecls");
            let after_two = strict_cache.read().unwrap().evidence_bytes;
            assert!(after_two > 0);

            resolver
                .global_candidates(
                    &strict_cache,
                    "src/three_a.ts",
                    LangFamily::JsTs,
                    "threeDecls",
                    false,
                    strict_limits,
                )
                .expect("strict threeDecls");
            assert!(strict_cache.read().unwrap().evidence_bytes > after_two);

            // Degrade mode: 1 decl charges 0 evidence; 2 decls with keep=2 stays uncapped;
            // 3 decls with keep=2 truncates and sets cap.
            let degrade_limits = ResolutionLimits {
                ambiguity_evidence_bytes: 0,
                degraded_candidates: 2,
                on_exceed: LimitPolicy::Degrade,
                ..ResolutionLimits::default()
            };
            let degrade_cache = RwLock::new(GlobalCandidateCache {
                degrade: true,
                ..Default::default()
            });
            let d1 = resolver
                .global_candidates(
                    &degrade_cache,
                    "src/one.ts",
                    LangFamily::JsTs,
                    "singleDecl",
                    false,
                    degrade_limits,
                )
                .expect("degrade singleDecl");
            assert!(d1.cap.is_none());
            assert_eq!(degrade_cache.read().unwrap().evidence_bytes, 0);

            let d2 = resolver
                .global_candidates(
                    &degrade_cache,
                    "src/two_a.ts",
                    LangFamily::JsTs,
                    "twoDecls",
                    false,
                    degrade_limits,
                )
                .expect("degrade twoDecls");
            assert!(
                d2.cap.is_none(),
                "candidates.len() == keep must not mark set capped"
            );
            assert_eq!(d2.rows.len(), 2);
            let deg_after_two = degrade_cache.read().unwrap().evidence_bytes;
            assert!(deg_after_two > 0);

            let d3 = resolver
                .global_candidates(
                    &degrade_cache,
                    "src/three_a.ts",
                    LangFamily::JsTs,
                    "threeDecls",
                    false,
                    degrade_limits,
                )
                .expect("degrade threeDecls");
            assert!(
                d3.cap.is_some(),
                "candidates.len() > keep must truncate and set cap"
            );
            assert_eq!(d3.rows.len(), 2);
            assert!(degrade_cache.read().unwrap().evidence_bytes > deg_after_two);

            // CStyle header + unique impl collapses to the single implementation.
            assert_eq!(
                resolver.symbol_index_get("renderWidget").map(<[_]>::len),
                Some(2),
                "both header declaration and impl definition must be indexed"
            );
            let cpp = resolver
                .global_candidates(
                    &strict_cache,
                    "cpp/widget.cpp",
                    LangFamily::CStyle,
                    "renderWidget",
                    false,
                    strict_limits,
                )
                .expect("cpp collapse");
            assert_eq!(cpp.rows.len(), 1);
            assert_eq!(cpp.rows[0].0, "cpp/widget.cpp");
        }

        #[test]
        fn streamed_chunk_reuse_checks_content_hash_and_dependencies() {
            let exts = vec![
                extract_file("src/a.ts", "export function target() { return 1; }\n"),
                extract_file("src/b.ts", "export function callB() { return target(); }\n"),
                extract_file("src/c.ts", "export function callC() { return target(); }\n"),
                extract_file("src/d.ts", "export function callD() { return target(); }\n"),
            ];
            let mut resolver = Resolver::new();
            resolver.index_extractions(&exts);
            let seam_state = SeamIndexState::default();
            let limits = ResolutionLimits::default();

            let make_reused = |hash: u64, deps: Vec<(u64, u64)>| ReusedFileResolution {
                content_hash: hash,
                edges: Vec::new(),
                index_deps: deps,
                unresolved: Vec::new(),
                package_groups: BTreeMap::new(),
            };

            let mut reused = BTreeMap::new();
            // Matching hash AND matching deps -> reused (skipped).
            reused.insert(
                "src/b.ts".to_string(),
                make_reused(exts[1].content_hash, Vec::new()),
            );
            // Mismatched hash, matching deps -> must re-resolve.
            reused.insert(
                "src/c.ts".to_string(),
                make_reused(exts[2].content_hash.wrapping_add(1), Vec::new()),
            );
            // Matching hash, mismatched deps -> must re-resolve.
            reused.insert(
                "src/d.ts".to_string(),
                make_reused(exts[3].content_hash, vec![(u64::MAX, 1)]),
            );

            let mut sink = RecordingSink::new();
            let summary = resolver
                .resolve_all_streaming_from_chunks_with_limits_reusing(
                    exts.len(),
                    &seam_state,
                    limits,
                    &reused,
                    2,
                    |start, count| Ok(exts[start..(start + count).min(exts.len())].to_vec()),
                    &mut sink,
                )
                .expect("streamed reuse resolve");

            // Only src/b.ts is reused; src/a.ts, src/c.ts, src/d.ts are resolved.
            assert_eq!(summary.files_resolved, 3);
            assert!(
                sink.edges.iter().all(|e| e.source_file != "src/b.ts"),
                "reused src/b.ts must not emit newly resolved edges"
            );
            assert!(
                sink.edges.iter().any(|e| e.source_file == "src/c.ts"),
                "mismatched content_hash must force re-resolution"
            );
            assert!(
                sink.edges.iter().any(|e| e.source_file == "src/d.ts"),
                "mismatched index_deps must force re-resolution"
            );
        }

        #[derive(Default)]
        struct ReuseSink(BTreeMap<String, crate::resolver::ReusedFileResolution>);

        impl ResolutionChunkSink for ReuseSink {
            fn reset_for_retry(&mut self) -> Result<(), String> {
                self.0.clear();
                Ok(())
            }

            fn accept_chunk(&mut self, chunk: Vec<ChunkFileOutput<'_>>) -> Result<(), String> {
                for item in chunk {
                    self.0.insert(
                        item.file_path.to_string(),
                        crate::resolver::ReusedFileResolution {
                            content_hash: item.content_hash,
                            edges: item.edges,
                            unresolved: item.unresolved,
                            package_groups: item.package_groups,
                            index_deps: item.index_deps,
                        },
                    );
                }
                Ok(())
            }
        }

        /// A shared candidate set is computed by whichever file asks first. A
        /// declaring file needs no visibility answer about its own declaration, so
        /// the set it leaves behind must still name that dependency for the files
        /// that do.
        #[test]
        fn a_reused_caller_is_invalidated_when_a_declaration_loses_its_export() {
            let caller = extract_file("src/Caller.swift", "class D { func baz() { foo() } }\n");
            let declaring = |access: &str| {
                extract_file(
                    "src/Declaring.swift",
                    &format!(
                        "class C {{ {access}func foo() {{}} }}\nclass E {{ func bar() {{ foo() }} }}\n"
                    ),
                )
            };
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .expect("1-thread pool");
            let run =
                |exts: &[devmap_extract::model::Extraction],
                 reused: &BTreeMap<String, crate::resolver::ReusedFileResolution>| {
                    let mut resolver = Resolver::new();
                    resolver.index_extractions(exts);
                    let mut seam_state = SeamIndexState::default();
                    for ext in exts {
                        seam_state.insert_file(ext);
                    }
                    let mut sink = ReuseSink::default();
                    pool.install(|| {
                        resolver.resolve_all_streaming_from_chunks_with_limits_reusing(
                            exts.len(),
                            &seam_state,
                            ResolutionLimits::default(),
                            reused,
                            // One file per chunk, so the declaring file, listed
                            // first, is the one that computes the shared set.
                            1,
                            |start, count| {
                                Ok(exts[start..(start + count).min(exts.len())].to_vec())
                            },
                            &mut sink,
                        )
                    })
                    .expect("streamed resolve");
                    sink.0
                };
            let targets = |file: &crate::resolver::ReusedFileResolution| {
                format!("{:?} {:?}", file.edges, file.unresolved)
            };
            let free = extract_file("src/Free.swift", "func foo() {}\n");

            let before = run(
                &[declaring(""), caller.clone(), free.clone()],
                &BTreeMap::new(),
            );
            let after = [declaring("private "), caller.clone(), free];
            let cold = run(&after, &BTreeMap::new());
            assert_ne!(
                targets(&before["src/Caller.swift"]),
                targets(&cold["src/Caller.swift"]),
                "the edit must change the caller's answer for this to test anything"
            );
            let warm = run(&after, &before);
            assert_eq!(
                targets(&warm["src/Caller.swift"]),
                targets(&cold["src/Caller.swift"])
            );
        }
    }
}
