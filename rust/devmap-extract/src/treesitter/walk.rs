use super::*;

/// The `File`-node-only extraction both no-parse paths publish.
pub(super) fn unparsed_extraction(
    path: &str,
    lang: &str,
    source: &str,
    engine: ExtractionEngine,
    parse_outcome: ParseOutcome,
) -> Extraction {
    Extraction {
        file_path: path.to_string(),
        language: lang.to_string(),
        content_hash: source_identity(source),
        engine,
        parse_outcome,
        // The File node is still emitted: being unable to parse a file is not a
        // reason to deny it exists, and every edge that targets it needs a node.
        symbols: vec![ExtractedSymbol {
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            qualified_name: path.to_string(),
            kind: SymbolKind::File,
            span: Span {
                start_byte: 0,
                end_byte: source.len(),
            },
            is_exported: true,
            docstring: None,
            signature: None,
            parent_symbol: None,
            body_signature: None,
            declaration_hash: None,
            return_type: None,
        }],
        imports: Vec::new(),
        calls: Vec::new(),
        exports: Vec::new(),
        references: Vec::new(),
        diagnostics: Vec::new(),
        routes: Vec::new(),
        wiring: extract_wiring_annotations(path, source),
        go_package: None,
        jvm_package: None,
        scope_receivers: Vec::new(),
        swift_type_aliases: Vec::new(),
        go_build_constrained: false,
        go_interface_methods: Vec::new(),
        go_method_params: Vec::new(),
        go_member_names: None,
        go_facts: None,
        scope_locals: Vec::new(),
        rust_inline_modules: Vec::new(),
        rust_scope_facts: None,
        rust_deref_targets: Vec::new(),
        rust_blanket_impl_params: Vec::new(),
        rust_implicit_calls: Vec::new(),
        rust_try_conversions: Vec::new(),
        local_bindings: Vec::new(),
        source_code: Some(source.to_string()),
        literals: Vec::new(),
        js_objects: Vec::new(),
        jvm_decls: Vec::new(),
        package_scopes: Vec::new(),
        local_extents: Vec::new(),
        decl_gaps: Vec::new(),
        recovered_decl_ranges: Vec::new(),
        dynamic_dispatch: Vec::new(),
        tu_private_statics: Vec::new(),
        java_facts: None,
        cpp_usings: Vec::new(),
        cpp_namespace_scopes: Vec::new(),
        cpp_using_extracted: false,
        csharp_usings: Vec::new(),
        csharp_namespace_scopes: Vec::new(),
        csharp_using_extracted: false,
    }
}

pub(super) fn unavailable_extraction(path: &str, lang: &str, source: &str) -> Extraction {
    // Whether a grammar was ever expected for this format. A `.proto` or `.ps1`
    // with no linked grammar is a gap in coverage; a `.md` is not, and K5 is
    // the record of what conflating them cost — 294 of 1,310 files reported as
    // parse failures, all prose and data, hiding the 16 real ones.
    let declarative = crate::fallback::applies_to(lang);
    let scan = if declarative {
        // The language, not just the path: two of the languages this tier serves
        // — `css` and `html` — are read by `crate::markup` rather than by the
        // line scanner, and the dispatch belongs to the tier, not here.
        crate::fallback::scan_declarations_in(lang, path, source)
    } else {
        // Prose and data formats declare nothing; see
        // `fallback::NON_DECLARATIVE_LANGUAGES` for what scanning them produced.
        crate::fallback::FallbackScan {
            symbols: Vec::new(),
            references: Vec::new(),
            truncated: 0,
            skipped_long_lines: 0,
            unread_bytes: 0,
            calls: Vec::new(),
            truncated_calls: 0,
        }
    };
    let recovered_count = scan.symbols.len();
    // A reader ran over this file and produced an answer — either because it
    // found declarations, or because the language has a reader of its own and
    // that reader found none.
    //
    // The second half is load-bearing and was not here at first. `html` and `css`
    // moved out of `NON_DECLARATIVE_LANGUAGES` when `crate::markup` gave them a
    // reader, and a page with no ids then landed in the `(false, true)` arm —
    // "a grammar was wanted for this language and was not there" — so every
    // `.html` and `.css` file without an anchor or a rule counted as a parse
    // failure. That is the K5 defect exactly, and the store's
    // `k5_prose_formats_are_not_parse_failures_but_broken_files_still_are`
    // caught it. Finding nothing in a file that declares nothing is a completed
    // read, and it must not report what a failed one reports.
    let recovered = recovered_count > 0 || crate::fallback::has_dedicated_reader(lang);

    // The `File` node, which this path used to omit entirely.
    //
    // It is pushed on the tree-sitter path above as the first symbol of every
    // parsed file, but that push sits *inside* the `if let Some(ts_lang)` block,
    // so a file with no linked grammar was recorded in `generation_files` and
    // contributed nothing to the graph: not addressable by a file-level query,
    // and unusable as the target of any edge. That is placement, not design —
    // nothing downstream wants a nodeless file.
    //
    // Emitted for *every* grammarless file, including the prose and data
    // formats that get no declaration scan. Being unable to recover a file's
    // declarations is not a reason to deny that the file exists; a Markdown
    // document that something links to still has to be a valid edge target.
    //
    // Safe against the dead-code surface by construction: `File` nodes are
    // exempt in `liveness.rs` (both the Go duplicate-identity count and the
    // dead-symbol sweep) and are skipped as `Contains` sources in the resolver,
    // so this widens what the graph can address without adding a single
    // dead-symbol candidate.
    let mut symbols = Vec::with_capacity(scan.symbols.len() + 1);
    symbols.push(ExtractedSymbol {
        name: path.rsplit('/').next().unwrap_or(path).to_string(),
        qualified_name: path.to_string(),
        kind: SymbolKind::File,
        span: Span {
            start_byte: 0,
            end_byte: source.len(),
        },
        is_exported: true,
        docstring: None,
        signature: None,
        parent_symbol: None,
        // A file has no body to fingerprint; clone detection is over symbol
        // bodies, and `None` means "not computed", never "no duplicates".
        body_signature: None,
        declaration_hash: None,
        return_type: None,
    });
    symbols.extend(scan.symbols);
    let mut diagnostics: Vec<String> = Vec::new();
    if scan.truncated > 0 {
        // Reported, not silently dropped: the symbol list is a prefix, and a
        // consumer that reads it as complete would conclude the rest of the
        // file declares nothing.
        diagnostics.push(format!(
            "fallback declaration scan stopped at {} symbols; {} more were dropped",
            crate::fallback::MAX_FALLBACK_SYMBOLS,
            scan.truncated
        ));
    }
    Extraction {
        file_path: path.to_string(),
        language: lang.to_string(),
        content_hash: source_identity(source),
        engine: match (recovered, declarative) {
            (true, _) => ExtractionEngine::RegexFallback {
                requested_language: lang.to_string(),
            },
            // A grammar was wanted for this language and was not there: a real
            // gap, and `Extraction::is_parse_failure` counts it.
            (false, true) => ExtractionEngine::Unavailable {
                requested_language: lang.to_string(),
            },
            // Prose or data. No grammar was ever expected, so this is not a
            // failure to report — see `ExtractionEngine::NotApplicable`.
            (false, false) => ExtractionEngine::NotApplicable {
                language: lang.to_string(),
            },
        },
        parse_outcome: match (recovered, declarative) {
            // The dropped count rides on the *reason*, not on `diagnostics`.
            // `for_durable_store` clears `diagnostics` before the payload is
            // written to `generation_files.extraction_json` and the extraction
            // cache, and nothing in the workspace reads that field in
            // production — so the truncation the scanner correctly computed was
            // erased on the way to storage, and the stored record of a 2,500
            // declaration file read as a complete recovery of 2,000. A
            // truncation is part of the result, not a note about it.
            (true, _) => ParseOutcome::Fallback {
                reason: {
                    // Two different ways to lose a declaration, and they are
                    // not interchangeable. The scan cap drops declarations the
                    // scanner *counted*, so the true total is known exactly.
                    // A skipped line was never pattern-matched at all, so how
                    // many declarations it held is unknown — which makes the
                    // total a lower bound, and saying so is the whole point.
                    let counted_total = recovered_count + scan.truncated;
                    let mut caveats = Vec::new();
                    if scan.truncated > 0 {
                        caveats.push(format!("{} dropped at the scan cap", scan.truncated));
                    }
                    if scan.skipped_long_lines > 0 {
                        caveats.push(format!(
                            "{} line(s) over {} bytes never scanned, so the total is a lower \
                             bound",
                            scan.skipped_long_lines,
                            crate::fallback::MAX_LINE_BYTES
                        ));
                    }
                    // A third way to lose a declaration, and the only one the
                    // markup and stylesheet readers can hit: a byte cap stopped
                    // the reader partway through the file. Like a skipped line
                    // and unlike the scan cap, what those bytes held was never
                    // counted, so the total is a lower bound.
                    if scan.unread_bytes > 0 {
                        caveats.push(format!(
                            "{} byte(s) never read at a reader's byte cap, so the total is a \
                             lower bound",
                            scan.unread_bytes
                        ));
                    }
                    if scan.truncated_calls > 0 {
                        caveats.push(format!(
                            "{} call site(s) dropped at the scan cap, so the call list is a \
                             prefix",
                            scan.truncated_calls
                        ));
                    }
                    // The "X of Y" form is used only when Y is genuinely
                    // known — that is, when every declaration was counted and
                    // some were dropped afterwards. If a line was never
                    // scanned, printing "2 of 2" would state a total the
                    // scanner cannot know, which is the same overclaim in a
                    // smaller font.
                    let counted = if scan.truncated > 0 {
                        format!("{recovered_count} of {counted_total} declaration(s)")
                    } else {
                        format!("{recovered_count} declaration(s)")
                    };
                    if caveats.is_empty() {
                        format!(
                            "no linked tree-sitter grammar for {lang}; {counted} recovered by \
                             pattern"
                        )
                    } else {
                        format!(
                            "no linked tree-sitter grammar for {lang}; {counted} recovered by \
                             pattern, {} — the symbol list is a prefix, not a set",
                            caveats.join(" and ")
                        )
                    }
                },
            },
            (false, true) => ParseOutcome::Failed {
                reason: format!("no linked tree-sitter grammar for {lang}"),
            },
            (false, false) => ParseOutcome::Failed {
                reason: format!(
                    "{lang} is a prose/data format with no declarations to parse; \
                     indexed as a File node"
                ),
            },
        },
        symbols,
        imports: Vec::new(),
        // A pattern reader can recognize `onclick="kept()"` or `url(...)`.
        // That site belongs on the unresolved ledger. It does not belong in
        // `calls`: this outcome is Fallback, and a Fallback file publishes no
        // call edges — a consumer cannot tell one from a call a grammar saw.
        // The reference is the record. `for_durable_store` keeps it when the
        // language has no call extractor and `calls` is empty.
        calls: Vec::new(),
        exports: Vec::new(),
        // Empty for the line scanner, which recovers declarations only. The
        // markup and stylesheet readers behind this same tier do read uses — a
        // `class` attribute, a `var(--x)` — and dropping them here would index
        // one half of a contract that only means anything as a pair. Call-shaped
        // sites from those readers ride along as `ReferenceKind::Call`.
        references: {
            let mut references = scan.references;
            references.extend(scan.calls.into_iter().map(|call| ExtractedReference {
                name: call.callee_name,
                kind: ReferenceKind::Call,
                span: call.span,
                enclosing_symbol: call.caller_symbol,
                assigned_to: None,
                receiver_expr: call.receiver_expr,
            }));
            references
        },
        diagnostics,
        routes: Vec::new(),
        wiring: extract_wiring_annotations(path, source),
        go_package: None,
        jvm_package: None,
        scope_receivers: Vec::new(),
        swift_type_aliases: Vec::new(),
        go_build_constrained: false,
        go_interface_methods: Vec::new(),
        go_method_params: Vec::new(),
        go_member_names: None,
        go_facts: None,
        scope_locals: Vec::new(),
        rust_inline_modules: Vec::new(),
        rust_scope_facts: None,
        rust_deref_targets: Vec::new(),
        rust_blanket_impl_params: Vec::new(),
        rust_implicit_calls: Vec::new(),
        rust_try_conversions: Vec::new(),
        local_bindings: Vec::new(),
        source_code: Some(source.to_string()),
        literals: Vec::new(),
        js_objects: Vec::new(),
        jvm_decls: Vec::new(),
        package_scopes: Vec::new(),
        local_extents: Vec::new(),
        decl_gaps: Vec::new(),
        recovered_decl_ranges: Vec::new(),
        dynamic_dispatch: Vec::new(),
        tu_private_statics: Vec::new(),
        java_facts: None,
        cpp_usings: Vec::new(),
        cpp_namespace_scopes: Vec::new(),
        cpp_using_extracted: false,
        csharp_usings: Vec::new(),
        csharp_namespace_scopes: Vec::new(),
        csharp_using_extracted: false,
    }
}

/// Bitflags precomputed per tree-sitter `kind_id()` so the unified pre-order
/// walk dispatches to fused visitors via a single table lookup instead of
/// repeated string comparisons.
const FLAG_HERITAGE: u32 = 1 << 0;
const FLAG_ENTRY_LITERAL: u32 = 1 << 1;
const FLAG_ENTRY_CALLABLE: u32 = 1 << 2;
const FLAG_ENTRY_BINDING: u32 = 1 << 3;
const FLAG_CALLABLE: u32 = 1 << 4;
const FLAG_CLOSURE_EXPR: u32 = 1 << 5;
const FLAG_SITE_SCOPE: u32 = 1 << 6;
const FLAG_LOCAL_IDENT: u32 = 1 << 7;
const FLAG_LITERAL_STRING: u32 = 1 << 8;
const FLAG_RUST_CONST_OR_STATIC: u32 = 1 << 9;
const FLAG_RUST_IDENT: u32 = 1 << 10;
const FLAG_RUST_ITEM_FACT: u32 = 1 << 11;
const FLAG_RUST_IMPLICIT_CALL: u32 = 1 << 12;
const FLAG_RUST_FUNCTION_ITEM: u32 = 1 << 13;
const FLAG_JS_OBJECT_DECL: u32 = 1 << 14;
const FLAG_JAVA_TYPE_PARAMS: u32 = 1 << 15;

const CALLABLE_NODE_KINDS: &[&str] = &[
    "function_definition",
    "function_declaration",
    "method_definition",
    "function_item",
    "function_signature_item",
    "method_declaration",
    "generator_function_declaration",
    "generator_function",
    "arrow_function",
    "function_expression",
    "lambda",
    "closure_expression",
    "lambda_literal",
];

const LOCAL_IDENT_KINDS: &[&str] = &[
    "identifier",
    "simple_identifier",
    "shorthand_property_identifier",
    "shorthand_property_identifier_pattern",
];

const RUST_ITEM_FACT_KINDS: &[&str] = &[
    "mod_item",
    "block",
    "call_expression",
    "macro_invocation",
    "attribute_item",
    "inner_attribute_item",
    "use_declaration",
    "extern_crate_declaration",
    "macro_definition",
    "impl_item",
    "trait_item",
    "function_item",
    "struct_item",
    "enum_item",
    "union_item",
    "const_item",
    "static_item",
    "type_item",
    "function_signature_item",
];

const RUST_IMPLICIT_CALL_KINDS: &[&str] = &[
    "binary_expression",
    "compound_assignment_expr",
    "index_expression",
    "let_declaration",
];

const JS_OBJECT_DECL_KINDS: &[&str] = &[
    "variable_declarator",
    "function_declaration",
    "generator_function_declaration",
];

struct KindTable {
    flags: Vec<u32>,
}

impl KindTable {
    fn build(ts_lang: &tree_sitter::Language, lang: &str) -> Self {
        let mut flags = vec![0u32; ts_lang.node_kind_count()];
        let mut mark = |kinds: &[&str], bit: u32| {
            for kind in kinds {
                let id = ts_lang.id_for_node_kind(kind, true) as usize;
                if id != 0 && id < flags.len() {
                    flags[id] |= bit;
                }
            }
        };

        mark(crate::heritage::relevant_node_kinds(lang), FLAG_HERITAGE);

        let (entry_lits, entry_callables, entry_bindings) =
            crate::entry_names::relevant_node_kinds(lang);
        mark(entry_lits, FLAG_ENTRY_LITERAL);
        mark(entry_callables, FLAG_ENTRY_CALLABLE);
        mark(entry_bindings, FLAG_ENTRY_BINDING);

        mark(CALLABLE_NODE_KINDS, FLAG_CALLABLE | FLAG_SITE_SCOPE);
        mark(&["closure_expression"], FLAG_CLOSURE_EXPR);
        if lang == "swift" {
            mark(&["init_declaration", "deinit_declaration"], FLAG_SITE_SCOPE);
        }
        if lang == "java" {
            mark(&["constructor_declaration"], FLAG_SITE_SCOPE);
            mark(&["type_parameters"], FLAG_JAVA_TYPE_PARAMS);
        }

        mark(LOCAL_IDENT_KINDS, FLAG_LOCAL_IDENT);
        mark(
            crate::literals::string_node_kinds(lang),
            FLAG_LITERAL_STRING,
        );

        if lang == "rust" {
            mark(&["const_item", "static_item"], FLAG_RUST_CONST_OR_STATIC);
            mark(&["identifier"], FLAG_RUST_IDENT);
            mark(RUST_ITEM_FACT_KINDS, FLAG_RUST_ITEM_FACT);
            mark(RUST_IMPLICIT_CALL_KINDS, FLAG_RUST_IMPLICIT_CALL);
            mark(&["function_item"], FLAG_RUST_FUNCTION_ITEM);
        }
        if matches!(lang, "javascript" | "typescript" | "tsx") {
            mark(JS_OBJECT_DECL_KINDS, FLAG_JS_OBJECT_DECL);
        }

        Self { flags }
    }

    #[inline]
    fn get(&self, kind_id: u16) -> u32 {
        self.flags.get(kind_id as usize).copied().unwrap_or(0)
    }
}

thread_local! {
    static KIND_TABLES: std::cell::RefCell<HashMap<String, std::sync::Arc<KindTable>>> =
        std::cell::RefCell::new(HashMap::new());
}

fn kind_table_for(ts_lang: &tree_sitter::Language, lang: &str) -> std::sync::Arc<KindTable> {
    KIND_TABLES.with(|cache| {
        if let Some(table) = cache.borrow().get(lang) {
            return std::sync::Arc::clone(table);
        }
        let table = std::sync::Arc::new(KindTable::build(ts_lang, lang));
        cache
            .borrow_mut()
            .insert(lang.to_string(), std::sync::Arc::clone(&table));
        table
    })
}

/// Auxiliary facts collected during [`walk_tree_fused`] in the same single
/// pre-order `TreeCursor` traversal as `extract_node`.
pub(super) struct FusedWalkOutput<'tree> {
    pub(super) completed: bool,
    pub(super) entry_name_refs: Vec<ExtractedReference>,
    pub(super) site_contexts: SiteContextMap<'tree>,
    pub(super) callable_nodes: Vec<Node<'tree>>,
    pub(super) java_has_type_parameters: bool,
    pub(super) raw_literals: crate::literals::RawLiteralsCollector,
    pub(super) rust_item_facts: RustItemFacts,
    pub(super) rust_implicit_calls: Vec<ExtractedCall>,
    pub(super) rust_try_conversions: Vec<ExtractedCall>,
    pub(super) js_objects: crate::jsobjects::JsObjectsCollector,
}

struct ScopeLocalFrame {
    depth: usize,
    scope_id: usize,
    already_cached: bool,
    locals: HashSet<String>,
    module_bindings: HashSet<String>,
}

impl ScopeLocalFrame {
    fn new(depth: usize, scope_id: usize) -> Self {
        Self {
            depth,
            scope_id,
            already_cached: scope_locals_cached(scope_id),
            locals: HashSet::new(),
            module_bindings: HashSet::new(),
        }
    }

    fn finish_and_seed(mut self) {
        if self.already_cached || walk_overran() || scope_locals_cached(self.scope_id) {
            return;
        }
        if !self.module_bindings.is_empty() {
            self.locals
                .retain(|name| !self.module_bindings.contains(name));
        }
        seed_scope_locals_if_absent(self.scope_id, self.locals);
    }
}

/// Single iterative pre-order `TreeCursor` pass over `root` that fuses
/// `extract_node`, heritage references, `entry_names`, lexical site context
/// recording, per-scope local pre-warming, raw literal collection, and
/// language-specific fact collectors into one traversal with an inline
/// ancestor/previous-sibling stack.
#[allow(clippy::too_many_arguments)]
pub(super) fn walk_tree_fused<'tree>(
    root: Node<'tree>,
    ts_lang: &tree_sitter::Language,
    source: &str,
    lang: &str,
    file_symbol_name: &str,
    symbols: &mut Vec<ExtractedSymbol>,
    imports: &mut Vec<ExtractedImport>,
    calls: &mut Vec<ExtractedCall>,
    exports: &mut Vec<ExtractedExport>,
    references: &mut Vec<ExtractedReference>,
    wiring: &mut Vec<WiringAnnotation>,
    deadline: std::time::Instant,
) -> FusedWalkOutput<'tree> {
    let table = kind_table_for(ts_lang, lang);
    let is_rust = lang == "rust";
    let is_js = matches!(lang, "javascript" | "typescript" | "tsx");
    let is_kotlin = lang == "kotlin";

    let mut entry_names = crate::entry_names::EntryNamesCollector::new(lang);
    let mut raw_literals = crate::literals::RawLiteralsCollector::new(lang);
    let mut rust_item_facts = RustItemFactsCollector::new();
    let mut rust_implicit_calls = RustImplicitCallsCollector::new();
    let mut rust_try_conversions = RustTryConversionsCollector::new();
    let mut js_objects = crate::jsobjects::JsObjectsCollector::new();

    let mut site_contexts = SiteContextMap::default();
    let mut current_scope_chain: Option<u32> = None;
    let mut scope_chain_stack: Vec<(usize, Option<u32>)> = Vec::new();
    let mut wanted_spans: HashMap<(usize, usize), u32> = HashMap::new();
    let mut wanted_pop_stack: Vec<(usize, (usize, usize))> = Vec::new();

    let mut callable_nodes: Vec<Node<'tree>> = Vec::new();
    let mut java_has_type_parameters = false;
    let mut local_frames: Vec<ScopeLocalFrame> = vec![ScopeLocalFrame::new(0, root.id())];
    let mut charged_depth: Option<usize> = None;

    let walk_guard = crate::parent_index::ActiveWalkGuard::new(root);
    let mut cursor = root.walk();
    let mut depth: usize = 0;
    let mut prev_sibling: Option<Node<'tree>> = None;
    let mut since_check = 0u32;
    let mut visited: usize = 0;
    let mut completed = true;

    'walk: loop {
        visited += 1;
        if visited > MAX_WALK_NODES {
            WALK_OVERRAN.with(|slot| slot.set(true));
            completed = false;
            break;
        }
        if symbols.len().saturating_sub(1) > MAX_FILE_SYMBOLS {
            WALK_OVERRAN.with(|slot| slot.set(true));
            completed = false;
            break;
        }
        if walk_overran() {
            completed = false;
            break;
        }
        since_check += 1;
        if since_check >= DEADLINE_CHECK_STRIDE {
            since_check = 0;
            if std::time::Instant::now() >= deadline {
                completed = false;
                break;
            }
        }

        let node = cursor.node();

        let node_span_key = (node.start_byte(), node.end_byte());
        if !wanted_spans.is_empty() && wanted_spans.contains_key(&node_span_key) {
            site_contexts
                .site_nodes
                .insert(node_span_key, (node, current_scope_chain));
        }

        let mut pushed_site_scope = false;
        let mut pushed_local_frame = false;

        if node.is_named() {
            walk_guard.set_current(node, prev_sibling);
            let flags = table.get(node.kind_id());

            if is_kotlin && charged_depth.is_none() && in_charged_region(node) {
                charged_depth = Some(depth);
            }
            let in_charged = charged_depth.is_some();

            // 1. Primary symbol / call / import / export / reference extraction.
            let calls_before = calls.len();
            let refs_before = references.len();
            extract_node(
                node,
                source,
                lang,
                file_symbol_name,
                symbols,
                imports,
                calls,
                exports,
                references,
                wiring,
            );
            // 2. Heritage references (gated by KindTable).
            if flags & FLAG_HERITAGE != 0 {
                crate::heritage::push_heritage_references(
                    node,
                    source,
                    lang,
                    file_symbol_name,
                    references,
                );
            }
            // 3. Rust implicit calls (operator / index / let-desugar).
            if is_rust
                && flags & FLAG_RUST_IMPLICIT_CALL != 0
                && rust_implicit_calls.on_node(node, source, file_symbol_name)
            {
                site_contexts
                    .site_nodes
                    .insert(node_span_key, (node, current_scope_chain));
                *wanted_spans.entry(node_span_key).or_insert(0) += 1;
                wanted_pop_stack.push((depth, node_span_key));
            }

            // Record lexical site contexts for any call or site-bound reference
            // emitted at `node`.
            let register_span =
                |span_key: (usize, usize),
                 site_contexts: &mut SiteContextMap<'tree>,
                 wanted_spans: &mut HashMap<(usize, usize), u32>,
                 wanted_pop_stack: &mut Vec<(usize, (usize, usize))>| {
                    if span_key == node_span_key {
                        site_contexts
                            .site_nodes
                            .insert(span_key, (node, current_scope_chain));
                        *wanted_spans.entry(span_key).or_insert(0) += 1;
                        wanted_pop_stack.push((depth, span_key));
                    } else if span_key.0 >= node_span_key.0 && span_key.1 <= node_span_key.1 {
                        *wanted_spans.entry(span_key).or_insert(0) += 1;
                        wanted_pop_stack.push((depth, span_key));
                    }
                };
            if calls.len() > calls_before {
                for call in &calls[calls_before..] {
                    register_span(
                        (call.span.start_byte, call.span.end_byte),
                        &mut site_contexts,
                        &mut wanted_spans,
                        &mut wanted_pop_stack,
                    );
                }
            }
            if references.len() > refs_before {
                for reference in &references[refs_before..] {
                    if matches!(
                        reference.kind,
                        ReferenceKind::Name | ReferenceKind::Call | ReferenceKind::Constructor
                    ) {
                        register_span(
                            (reference.span.start_byte, reference.span.end_byte),
                            &mut site_contexts,
                            &mut wanted_spans,
                            &mut wanted_pop_stack,
                        );
                    }
                }
            }

            // 4. Entry-name string literal references.
            if entry_names.is_active() {
                if flags & FLAG_ENTRY_LITERAL != 0 {
                    entry_names.on_literal(node, depth, source);
                } else if flags & FLAG_ENTRY_CALLABLE != 0 {
                    entry_names.on_callable(node, depth, source, file_symbol_name);
                } else if flags & FLAG_ENTRY_BINDING != 0 {
                    entry_names.on_binding(node, depth, source, lang);
                }
            }

            // 5. Raw literals candidate collection (settled after merge/cfg split).
            if raw_literals.is_active() {
                if flags & FLAG_LITERAL_STRING != 0 {
                    raw_literals.on_string_node(node, source);
                }
                if is_rust {
                    if flags & FLAG_RUST_CONST_OR_STATIC != 0 {
                        crate::parent_index::with_active_ancestors(node, |ancestors| {
                            raw_literals.on_rust_const_or_static(node, ancestors, source);
                        });
                    } else if flags & FLAG_RUST_IDENT != 0 {
                        raw_literals.on_rust_identifier(node);
                    }
                }
            }

            // 6. Language-specific fact collectors.
            if is_rust {
                if flags & FLAG_RUST_ITEM_FACT != 0 {
                    rust_item_facts.on_node(node, source);
                }
                if flags & FLAG_RUST_FUNCTION_ITEM != 0 {
                    rust_try_conversions.on_function_item(node, source, file_symbol_name);
                }
            }
            if is_js && flags & FLAG_JS_OBJECT_DECL != 0 {
                js_objects.on_node(node, source);
            }

            // 7. Scope-locals pre-warming and callable inventory.
            if !in_charged {
                if flags & FLAG_JAVA_TYPE_PARAMS != 0 {
                    java_has_type_parameters = true;
                }
                if flags & FLAG_LOCAL_IDENT != 0 {
                    if let Some(frame) = local_frames.last_mut() {
                        if !frame.already_cached && scope_locals_cached(frame.scope_id) {
                            frame.already_cached = true;
                        }
                        if !frame.already_cached
                            && is_defining_name(node, lang)
                            && !js_names_a_loaded_module(node, source)
                            && !is_js_export_specifier_name(node)
                        {
                            let name = get_node_text(node, source);
                            if is_user_ident(&name) {
                                if module_binding_is_symbol(node, source) {
                                    frame.module_bindings.insert(name);
                                } else if !is_symbol_binding(node, source) {
                                    frame.locals.insert(name);
                                }
                            }
                        }
                    }
                }
                if flags & FLAG_CALLABLE != 0 {
                    if flags & FLAG_CLOSURE_EXPR == 0 {
                        callable_nodes.push(node);
                    }
                    if depth > 0 {
                        local_frames.push(ScopeLocalFrame::new(depth, node.id()));
                        pushed_local_frame = true;
                    }
                }
            }

            if flags & FLAG_SITE_SCOPE != 0 {
                let idx = site_contexts.scope_chains.len() as u32;
                site_contexts.scope_chains.push(ScopeChainNode {
                    scope: node,
                    parent: current_scope_chain,
                });
                scope_chain_stack.push((depth, current_scope_chain));
                current_scope_chain = Some(idx);
                pushed_site_scope = true;
            }
        }

        if cursor.goto_first_child() {
            walk_guard.push_ancestor(node, prev_sibling);
            depth += 1;
            prev_sibling = None;
            continue;
        }

        // Leaf node: undo any frame pushed for `node` itself before moving on.
        if pushed_site_scope {
            if let Some((_, prev_chain)) = scope_chain_stack.pop() {
                current_scope_chain = prev_chain;
            }
        }
        if pushed_local_frame {
            if let Some(frame) = local_frames.pop() {
                frame.finish_and_seed();
            }
        }
        if charged_depth == Some(depth) {
            charged_depth = None;
        }
        while wanted_pop_stack.last().is_some_and(|&(d, _)| d >= depth) {
            let (_, key) = wanted_pop_stack.pop().unwrap();
            if let Some(count) = wanted_spans.get_mut(&key) {
                if *count <= 1 {
                    wanted_spans.remove(&key);
                } else {
                    *count -= 1;
                }
            }
        }
        if entry_names.is_active() {
            entry_names.leave_to_depth(depth);
        }

        loop {
            let left = cursor.node();
            if cursor.goto_next_sibling() {
                prev_sibling = Some(left);
                break;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
            walk_guard.pop_ancestor();
            depth -= 1;
            while scope_chain_stack.last().is_some_and(|&(d, _)| d >= depth) {
                let (_, prev_chain) = scope_chain_stack.pop().unwrap();
                current_scope_chain = prev_chain;
            }
            while local_frames
                .last()
                .is_some_and(|frame| frame.depth >= depth && frame.depth > 0)
            {
                let frame = local_frames.pop().unwrap();
                frame.finish_and_seed();
            }
            if charged_depth.is_some_and(|cd| cd >= depth) {
                charged_depth = None;
            }
            while wanted_pop_stack.last().is_some_and(|&(d, _)| d >= depth) {
                let (_, key) = wanted_pop_stack.pop().unwrap();
                if let Some(count) = wanted_spans.get_mut(&key) {
                    if *count <= 1 {
                        wanted_spans.remove(&key);
                    } else {
                        *count -= 1;
                    }
                }
            }
            if entry_names.is_active() {
                entry_names.leave_to_depth(depth);
            }
        }
    }

    if completed && !walk_overran() {
        while let Some(frame) = local_frames.pop() {
            frame.finish_and_seed();
        }
    }

    FusedWalkOutput {
        completed,
        entry_name_refs: entry_names.finish(),
        site_contexts,
        callable_nodes,
        java_has_type_parameters,
        raw_literals,
        rust_item_facts: if is_rust && completed {
            rust_item_facts.finish(true)
        } else {
            RustItemFacts::default()
        },
        rust_implicit_calls: if is_rust && completed {
            rust_implicit_calls.finish()
        } else {
            Vec::new()
        },
        rust_try_conversions: if is_rust && completed {
            rust_try_conversions.finish(source)
        } else {
            Vec::new()
        },
        js_objects,
    }
}

// Iterative pre-order cursor walk avoiding stack overflow on adversarially
// deep syntax while keeping `ActiveWalkGuard` populated for ancestor lookups.
#[allow(clippy::too_many_arguments)]
pub(super) fn walk_tree(
    root: Node,
    source: &str,
    lang: &str,
    file_symbol_name: &str,
    symbols: &mut Vec<ExtractedSymbol>,
    imports: &mut Vec<ExtractedImport>,
    calls: &mut Vec<ExtractedCall>,
    exports: &mut Vec<ExtractedExport>,
    references: &mut Vec<ExtractedReference>,
    wiring: &mut Vec<WiringAnnotation>,
    deadline: std::time::Instant,
) -> bool {
    let walk_guard = crate::parent_index::ActiveWalkGuard::new(root);
    let mut cursor = root.walk();
    let mut prev_sibling: Option<Node> = None;
    let mut since_check = 0u32;
    let mut visited: usize = 0;
    'walk: loop {
        visited += 1;
        if visited > MAX_WALK_NODES {
            WALK_OVERRAN.with(|slot| slot.set(true));
            return false;
        }
        if symbols.len().saturating_sub(1) > MAX_FILE_SYMBOLS {
            WALK_OVERRAN.with(|slot| slot.set(true));
            return false;
        }
        // A `Cell` read, cheap enough for every node, unlike a clock read.
        if walk_overran() {
            return false;
        }
        // The clock is read every `DEADLINE_CHECK_STRIDE` nodes rather than
        // every node: an ordinary file walks millions of nodes and each read is
        // a real cost, while the pathological case that needs bounding takes
        // orders of magnitude longer than the stride can hide.
        since_check += 1;
        if since_check >= DEADLINE_CHECK_STRIDE {
            since_check = 0;
            if std::time::Instant::now() >= deadline {
                return false;
            }
        }
        let node = cursor.node();
        if node.is_named() {
            walk_guard.set_current(node, prev_sibling);
            extract_node(
                node,
                source,
                lang,
                file_symbol_name,
                symbols,
                imports,
                calls,
                exports,
                references,
                wiring,
            );
            // Beside `extract_node` rather than inside it: heritage is one decision
            // that fifteen languages spell differently, and putting it in the
            // per-language match would scatter it across every arm.
            crate::heritage::push_heritage_references(
                node,
                source,
                lang,
                file_symbol_name,
                references,
            );
        }
        if cursor.goto_first_child() {
            walk_guard.push_ancestor(node, prev_sibling);
            prev_sibling = None;
            continue;
        }
        loop {
            let left = cursor.node();
            if cursor.goto_next_sibling() {
                prev_sibling = Some(left);
                break;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
            walk_guard.pop_ancestor();
        }
    }
    true
}

/// Nodes walked between deadline checks. See `walk_tree`.
pub(crate) const DEADLINE_CHECK_STRIDE: u32 = 256;

/// Maximum AST nodes visited during a single file's syntax tree walk.
pub(crate) const MAX_WALK_NODES: usize = 1_000_000;

/// The `{ a, b as c }` clause of a JavaScript/TypeScript import or export
/// statement, or `None` when the statement has no binding clause at all.
///
/// Located structurally because the text scan it replaces was wrong in both
/// directions on ordinary source. `text.find('{')` and `text.find('}')` were
/// taken independently with no ordering check, so
/// `export const isClose = (c) => c === '}' || c === '{';` — valid, idiomatic
/// JavaScript — produced an inverted slice range and panicked, aborting the
/// whole build (`extract_all` runs under rayon and release then used
/// `panic = "abort"`). With the two literals the other way round the same scan
/// did not panic; it fabricated an import *and* an export of a name spelled
/// `'`, which is the quieter half of the same defect. `export default function
/// f() { … }` was read the same way, with the function body parsed as a binding
/// list.
///
/// The grammar already answers the question exactly: a binding clause is an
/// `export_clause` (`export { … }`) or a `named_imports` (`import { … }`,
/// reached through the statement's `import_clause`), and a statement that has
/// neither binds no names. Both are direct or once-nested children, so this
/// looks no deeper and cannot mistake a nested object literal for a clause.
pub(super) fn js_binding_clause(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    let mut inner_cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "export_clause" | "named_imports" => return Some(child),
            "import_clause" => {
                for inner in child.named_children(&mut inner_cursor) {
                    if inner.kind() == "named_imports" {
                        return Some(inner);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// The local name a default import binds beside braced ones:
/// `Card` in `import Card, { memo } from './x'`. The grammar puts the default
/// as the first identifier of the `import_clause`.
pub(super) fn js_default_import_local(node: Node<'_>, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let clause = node
        .named_children(&mut cursor)
        .find(|child| child.kind() == "import_clause")?;
    let mut inner = clause.walk();
    let first = clause.named_children(&mut inner).next()?;
    (first.kind() == "identifier").then(|| get_node_text(first, source))
}

/// The local binding an `export default …` statement publishes, when the
/// statement names one: `export default function App() {}`,
/// `export default Card;`, `export default memo(Card);`.
///
/// A component wrapper ([`JS_FUNCTION_WRAPPERS`]) returns the component it was
/// given, so the default export is the wrapped identifier. Any other call
/// (`connect(mapState)(Card)`, `withRouter(Card)`) is not looked through — what
/// it returns is its own business — and neither is an anonymous function,
/// class or object.
pub(super) fn js_default_export_local(statement: Node<'_>, source: &str) -> Option<String> {
    if statement.kind() != "export_statement" {
        return None;
    }
    let mut cursor = statement.walk();
    let is_default = statement
        .children(&mut cursor)
        .any(|child| child.kind() == "default");
    if !is_default {
        return None;
    }
    if let Some(declaration) = statement.child_by_field_name("declaration") {
        return get_child_text(declaration, "name", source).filter(|name| !name.is_empty());
    }
    let mut value = statement.child_by_field_name("value")?;
    for _ in 0..=JS_WRAPPER_NESTING {
        match value.kind() {
            "identifier" => return Some(get_node_text(value, source)),
            "call_expression" => {
                let callee = value.child_by_field_name("function")?;
                if !JS_FUNCTION_WRAPPERS.contains(&get_node_text(callee, source).as_str()) {
                    return None;
                }
                value = value.child_by_field_name("arguments")?.named_child(0)?;
            }
            _ => return None,
        }
    }
    None
}

pub(super) fn find_string_child(node: Node, source: &str) -> Option<String> {
    if let Some(s) = node.child_by_field_name("source") {
        return Some(
            get_node_text(s, source)
                .trim_matches('"')
                .trim_matches('\'')
                .to_string(),
        );
    }
    let mut cursor = node.walk();
    for c in node.children(&mut cursor) {
        if c.kind() == "string" {
            return Some(
                get_node_text(c, source)
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string(),
            );
        }
    }
    None
}

/// Graph identity of the function or method lexically containing `node`.
///
/// Without this every call edge is attributed to the file rather than to the
/// caller, which collapses `app.py::my_func -> app.py::open` into
/// `app.py -> app.py::open` and erases caller granularity from impact and
/// trace. Returns `None` at file scope, where the file itself is the caller.
pub(crate) fn enclosing_callable_qualified(
    node: Node,
    source: &str,
    file_symbol_name: &str,
) -> Option<String> {
    let mut scope_node = node;
    let mut ancestor = bounded_parent(node);
    let mut names = Vec::new();
    let mut base = None;
    let mut since_check = 0;
    while let Some(parent) = ancestor {
        since_check += 1;
        if walk_overran() || (since_check >= PARENT_CHECK_STRIDE && walk_deadline_passed()) {
            return None;
        }
        if since_check >= PARENT_CHECK_STRIDE {
            since_check = 0;
        }
        // Python defaults are evaluated by the enclosing scope, before the
        // function's parameters exist. Calls in the body keep the callable.
        if parent.kind() == "function_definition"
            && scope_node.kind() == "call"
            && parent.child_by_field_name("name").is_some()
            && field_contains(parent, "parameters", scope_node)
        {
            ancestor = bounded_parent(parent);
            continue;
        }
        // Use the symbol emitter's canonical `Declaration` for C-family
        // callables so namespace, owner, and Objective-C `-`/`+` prefix match
        // `extract_node` by construction.
        if is_c_family_callable(parent) {
            if let Some(declaration) = c_family_declaration(parent, source) {
                base = Some(declaration.qualified(file_symbol_name));
                break;
            }
        }
        if let Some(name) = callable_binding_name(parent, source) {
            // Go receivers live on the declaration itself. Other method
            // owners are found through the same type lookup used by symbols.
            let owner = (parent.kind() == "method_declaration")
                .then(|| go_receiver(parent, source).map(|(_, type_name)| type_name))
                .flatten()
                .or_else(|| enclosing_type_name(parent, source));
            if let Some(type_name) = owner {
                base = Some(format!("{file_symbol_name}::{type_name}.{name}"));
                break;
            }
            // A member of a module-level object literal is qualified by the
            // object, as a class member is by its class.
            if let Some(object) = js_object_member_owner(parent) {
                if let Some(object_name) = get_child_text(object, "name", source) {
                    base = Some(format!("{file_symbol_name}::{object_name}.{name}"));
                    break;
                }
            }
            names.push(name);
            // This is the starting node the former recursive scope lookup
            // would receive, including its Python-default evaluation rules.
            scope_node = parent;
        }
        ancestor = bounded_parent(parent);
    }
    let mut qualified = match base {
        Some(base) => base,
        None => format!("{file_symbol_name}::{}", names.pop()?),
    };
    for name in names.iter().rev() {
        qualified.push('.');
        qualified.push_str(name);
    }
    Some(qualified)
}
