use super::*;

/// Languages handled by the dedicated post-walk access pass.
///
/// Kept strictly gated so non-priority grammars (C, C++, Java, Kotlin, Swift,
/// R, etc.) keep `access_mode: None` and `unrecorded_access_sites: None` with
/// zero behavior change.
pub(super) const PRIORITY_ACCESS_LANGUAGES: &[&str] =
    &["rust", "go", "typescript", "tsx", "python"];

pub(super) fn is_priority_language(lang: &str) -> bool {
    PRIORITY_ACCESS_LANGUAGES.contains(&lang)
}

/// Run the priority-language post-walk access pass over `root` and annotate or
/// recover `ReferenceKind::Name` entries on `extraction`.
///
/// Respects the shared extraction `deadline`. When the pass cannot classify a
/// site or stops early on deadline, unclassified references retain
/// `access_mode: None`, `extraction.unrecorded_access_sites` records the count,
/// and a diagnostic is emitted when the count is non-zero.
pub(super) fn run(
    root: Node,
    source: &str,
    lang: &str,
    file_symbol_name: &str,
    extraction: &mut Extraction,
    deadline: std::time::Instant,
) {
    if !is_priority_language(lang) {
        return;
    }

    let mut pass = AccessPass::new(source, lang, file_symbol_name, extraction, deadline);
    if std::time::Instant::now() >= deadline {
        pass.timed_out = true;
    } else {
        pass.collect_module_bindings(root);
        if !pass.timed_out {
            pass.walk_and_classify(root, extraction);
        }
    }

    let recovered = pass.recovered;
    let mut unrecorded = pass.unrecorded_sites;
    for reference in extraction.references.iter() {
        if reference.kind == ReferenceKind::Name && reference.access_mode.is_none() {
            unrecorded = unrecorded.saturating_add(1);
        }
    }
    if pass.timed_out && unrecorded == 0 {
        unrecorded = 1;
    }

    extraction.unrecorded_access_sites = Some(unrecorded);
    if unrecorded > 0 {
        extraction.diagnostics.push(format!(
            "{lang}: {unrecorded} access site(s) could not be classified by the post-walk access pass"
        ));
    }

    if recovered > 0 {
        fn tie_name<'r>(lang: &str, reference: &'r ExtractedReference) -> &'r str {
            if lang == "python" && reference.kind == ReferenceKind::Heritage {
                ""
            } else {
                reference.name.as_str()
            }
        }
        extraction.references.sort_by(|a, b| {
            (a.span.start_byte, a.span.end_byte, tie_name(lang, a)).cmp(&(
                b.span.start_byte,
                b.span.end_byte,
                tie_name(lang, b),
            ))
        });
        if extraction.references.len() > MAX_FILE_REFERENCES {
            extraction.references.truncate(MAX_FILE_REFERENCES);
        }
    }
}

fn merge_access_mode(existing: Option<AccessMode>, incoming: AccessMode) -> AccessMode {
    match (existing, incoming) {
        (None, mode) => mode,
        (Some(AccessMode::ReadWrite), _) | (_, AccessMode::ReadWrite) => AccessMode::ReadWrite,
        (Some(AccessMode::Read), AccessMode::Write)
        | (Some(AccessMode::Write), AccessMode::Read) => AccessMode::ReadWrite,
        (Some(AccessMode::Read), AccessMode::Read) => AccessMode::Read,
        (Some(AccessMode::Write), AccessMode::Write) => AccessMode::Write,
    }
}

#[derive(Default)]
struct ScopeFrame {
    locals: HashSet<String>,
    explicit_outer: HashSet<String>,
}

enum WalkEvent<'tree> {
    Enter { node: Node<'tree>, in_error: bool },
    ExitScope,
}

struct AccessPass<'a> {
    source: &'a str,
    lang: &'a str,
    file_symbol_name: &'a str,
    deadline: std::time::Instant,
    steps: u32,
    timed_out: bool,
    /// Map from `(start_byte, end_byte)` to indices into `extraction.references`
    /// for `ReferenceKind::Name` entries.
    name_spans: HashMap<(usize, usize), Vec<usize>>,
    /// Spans of `Call` / `Constructor` / `JsxTag` references so recovered
    /// bare-name references never duplicate a callee span.
    callee_spans: HashSet<(usize, usize)>,
    /// Spans already processed as a mutation/write/borrow target.
    handled_target_spans: HashSet<(usize, usize)>,
    /// First top-level declaration spans of module-level `Variable` symbols in
    /// Python so `COUNTER = 0` at module scope is not emitted as a write
    /// self-reference.
    module_var_decl_starts: HashSet<(String, usize)>,
    module_bindings: HashSet<String>,
    scopes: Vec<ScopeFrame>,
    unrecorded_sites: u32,
    recovered: usize,
}

impl<'a> AccessPass<'a> {
    fn new(
        source: &'a str,
        lang: &'a str,
        file_symbol_name: &'a str,
        extraction: &Extraction,
        deadline: std::time::Instant,
    ) -> Self {
        let mut name_spans: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
        let mut callee_spans: HashSet<(usize, usize)> = HashSet::new();
        for (idx, reference) in extraction.references.iter().enumerate() {
            let key = (reference.span.start_byte, reference.span.end_byte);
            match reference.kind {
                ReferenceKind::Name => {
                    name_spans.entry(key).or_default().push(idx);
                }
                ReferenceKind::Call | ReferenceKind::Constructor | ReferenceKind::JsxTag => {
                    callee_spans.insert(key);
                }
                _ => {}
            }
        }
        let mut module_var_decl_starts = HashSet::new();
        if lang == "python" {
            for symbol in &extraction.symbols {
                if symbol.kind == SymbolKind::Variable
                    && symbol.parent_symbol.as_deref() == Some(file_symbol_name)
                {
                    module_var_decl_starts.insert((symbol.name.clone(), symbol.span.start_byte));
                }
            }
        }
        Self {
            source,
            lang,
            file_symbol_name,
            deadline,
            steps: 0,
            timed_out: false,
            name_spans,
            callee_spans,
            handled_target_spans: HashSet::new(),
            module_var_decl_starts,
            module_bindings: HashSet::new(),
            scopes: Vec::new(),
            unrecorded_sites: 0,
            recovered: 0,
        }
    }

    fn check_deadline(&mut self) -> bool {
        if self.timed_out {
            return true;
        }
        self.steps += 1;
        if self.steps >= DEADLINE_CHECK_STRIDE {
            self.steps = 0;
            if std::time::Instant::now() >= self.deadline {
                self.timed_out = true;
                return true;
            }
        }
        false
    }

    fn is_valid_ident(&self, name: &str) -> bool {
        is_user_ident(name) || rust_reference_ident(self.lang, name)
    }

    fn is_blank_ident(name: &str) -> bool {
        !name.is_empty() && name.chars().all(|ch| ch == '_')
    }

    fn is_callable_kind(&self, kind: &str) -> bool {
        match self.lang {
            "python" => matches!(kind, "function_definition" | "lambda"),
            "go" => matches!(
                kind,
                "function_declaration" | "method_declaration" | "func_literal"
            ),
            "typescript" | "tsx" => matches!(
                kind,
                "function_declaration"
                    | "function_expression"
                    | "arrow_function"
                    | "method_definition"
                    | "generator_function"
                    | "generator_function_declaration"
            ),
            "rust" => matches!(kind, "function_item" | "closure_expression"),
            _ => false,
        }
    }

    fn is_explicit_outer(&self, name: &str) -> bool {
        self.lang == "python"
            && self
                .scopes
                .last()
                .is_some_and(|frame| frame.explicit_outer.contains(name))
    }

    fn is_shadowed_by_true_local(&self, name: &str) -> bool {
        if self.is_explicit_outer(name) {
            return false;
        }
        for frame in self.scopes.iter().rev() {
            if frame.explicit_outer.contains(name) {
                return false;
            }
            if frame.locals.contains(name) {
                return true;
            }
        }
        false
    }

    fn can_recover_outer_write(&self, name: &str) -> bool {
        if self.scopes.is_empty() {
            return false;
        }
        if self.lang == "python" {
            self.is_explicit_outer(name)
        } else {
            self.module_bindings.contains(name) && !self.is_shadowed_by_true_local(name)
        }
    }

    fn can_recover_outer_read(&self, name: &str) -> bool {
        if self.scopes.is_empty() {
            return false;
        }
        if self.lang == "python" {
            self.is_explicit_outer(name)
                || (self.module_bindings.contains(name) && !self.is_shadowed_by_true_local(name))
        } else {
            self.module_bindings.contains(name) && !self.is_shadowed_by_true_local(name)
        }
    }

    /// Collect module/package-level bindings from top-level declarations.
    fn collect_module_bindings(&mut self, root: Node) {
        let mut cursor = root.walk();
        let mut worklist = Vec::new();
        push_children_reversed(root, &mut cursor, &mut worklist);
        while let Some(node) = worklist.pop() {
            if self.check_deadline() {
                return;
            }
            match self.lang {
                "python" => match node.kind() {
                    "function_definition" | "class_definition" => {
                        if let Some(name_node) = node.child_by_field_name("name") {
                            let name = get_node_text(name_node, self.source);
                            if self.is_valid_ident(&name) {
                                self.module_bindings.insert(name);
                            }
                        }
                    }
                    "decorated_definition" => {
                        if let Some(def) = node.child_by_field_name("definition") {
                            worklist.push(def);
                        }
                    }
                    "expression_statement" => {
                        push_children_reversed(node, &mut cursor, &mut worklist);
                    }
                    "assignment" | "augmented_assignment" => {
                        if let Some(left) = node.child_by_field_name("left") {
                            let mut names = HashSet::new();
                            self.collect_pattern_idents(left, &mut names);
                            self.module_bindings.extend(names);
                        }
                    }
                    "import_statement" | "import_from_statement" => {
                        let mut cursor = node.walk();
                        for child in node.named_children(&mut cursor) {
                            match child.kind() {
                                "aliased_import" => {
                                    if let Some(alias) = child.child_by_field_name("alias") {
                                        let name = get_node_text(alias, self.source);
                                        if self.is_valid_ident(&name) {
                                            self.module_bindings.insert(name);
                                        }
                                    }
                                }
                                "dotted_name" => {
                                    let text = get_node_text(child, self.source);
                                    if let Some(first) = text.split('.').next() {
                                        if self.is_valid_ident(first) {
                                            self.module_bindings.insert(first.to_string());
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "if_statement" | "try_statement" | "with_statement" | "block"
                    | "else_clause" | "elif_clause" | "except_clause" | "finally_clause" => {
                        push_children_reversed(node, &mut cursor, &mut worklist);
                    }
                    _ => {}
                },
                "go" => match node.kind() {
                    "var_declaration" | "const_declaration" => {
                        push_children_reversed(node, &mut cursor, &mut worklist);
                    }
                    "var_spec" | "const_spec" => {
                        let mut cursor = node.walk();
                        for name_node in node.children_by_field_name("name", &mut cursor) {
                            let name = get_node_text(name_node, self.source);
                            if self.is_valid_ident(&name) && !Self::is_blank_ident(&name) {
                                self.module_bindings.insert(name);
                            }
                        }
                    }
                    "function_declaration" => {
                        if let Some(name_node) = node.child_by_field_name("name") {
                            let name = get_node_text(name_node, self.source);
                            if self.is_valid_ident(&name) {
                                self.module_bindings.insert(name);
                            }
                        }
                    }
                    _ => {}
                },
                "typescript" | "tsx" => match node.kind() {
                    "export_statement" | "lexical_declaration" | "variable_declaration" => {
                        push_children_reversed(node, &mut cursor, &mut worklist);
                    }
                    "variable_declarator" => {
                        if let Some(name_node) = node.child_by_field_name("name") {
                            let mut names = HashSet::new();
                            self.collect_pattern_idents(name_node, &mut names);
                            self.module_bindings.extend(names);
                        }
                    }
                    "function_declaration"
                    | "generator_function_declaration"
                    | "class_declaration"
                    | "abstract_class_declaration" => {
                        if let Some(name_node) = node.child_by_field_name("name") {
                            let name = get_node_text(name_node, self.source);
                            if self.is_valid_ident(&name) {
                                self.module_bindings.insert(name);
                            }
                        }
                    }
                    _ => {}
                },
                "rust" => match node.kind() {
                    "static_item" | "const_item" | "function_item" => {
                        if let Some(name_node) = node.child_by_field_name("name") {
                            let name = get_node_text(name_node, self.source);
                            if self.is_valid_ident(&name) {
                                self.module_bindings.insert(name);
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    fn collect_pattern_idents(&self, root: Node, out: &mut HashSet<String>) {
        let mut cursor = root.walk();
        let mut stack = vec![root];
        let mut steps = 0usize;
        while let Some(node) = stack.pop() {
            steps += 1;
            if steps > 1024 {
                break;
            }
            match node.kind() {
                "identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern" => {
                    let name = get_node_text(node, self.source);
                    if self.is_valid_ident(&name) && !Self::is_blank_ident(&name) {
                        out.insert(name);
                    }
                }
                "pair_pattern" => {
                    if let Some(value) = node.child_by_field_name("value") {
                        stack.push(value);
                    }
                }
                "assignment_pattern" | "object_assignment_pattern" => {
                    if let Some(left) = node.child_by_field_name("left") {
                        stack.push(left);
                    }
                }
                "default_parameter" | "typed_default_parameter" | "typed_parameter" => {
                    if let Some(name) = node.child_by_field_name("name") {
                        stack.push(name);
                    } else if let Some(first) = node.named_child(0) {
                        stack.push(first);
                    }
                }
                "required_parameter" | "optional_parameter" | "parameter" => {
                    if let Some(pat) = node.child_by_field_name("pattern") {
                        stack.push(pat);
                    } else if let Some(name) = node.child_by_field_name("name") {
                        stack.push(name);
                    }
                }
                "self_parameter" => {
                    out.insert("self".to_string());
                }
                "mut_pattern" => {
                    let mut cursor = node.walk();
                    for child in node.named_children(&mut cursor) {
                        if child.kind() != "mutable_specifier" {
                            stack.push(child);
                        }
                    }
                }
                "attribute"
                | "field_expression"
                | "selector_expression"
                | "member_expression"
                | "subscript"
                | "subscript_expression"
                | "index_expression" => {
                    // Member/subscript targets do not bind a bare local name.
                }
                _ => {
                    push_named_children(node, &mut cursor, &mut stack);
                }
            }
        }
    }

    /// Build the lexical scope frame for a callable node without descending
    /// into nested callables.
    fn build_scope_frame(&mut self, callable: Node) -> ScopeFrame {
        let mut frame = ScopeFrame::default();
        let mut cursor = callable.walk();
        let mut worklist = Vec::new();
        push_children_reversed(callable, &mut cursor, &mut worklist);

        while let Some(node) = worklist.pop() {
            if self.check_deadline() {
                break;
            }
            if self.is_callable_kind(node.kind()) {
                // Record a nested named function/class in the enclosing scope
                // without descending into its body.
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = get_node_text(name_node, self.source);
                    if self.is_valid_ident(&name) {
                        frame.locals.insert(name);
                    }
                }
                continue;
            }

            match self.lang {
                "python" => match node.kind() {
                    "parameters" | "lambda_parameters" => {
                        self.collect_pattern_idents(node, &mut frame.locals);
                        continue;
                    }
                    "global_statement" | "nonlocal_statement" => {
                        let mut cursor = node.walk();
                        for child in node.named_children(&mut cursor) {
                            if child.kind() == "identifier" {
                                let name = get_node_text(child, self.source);
                                if self.is_valid_ident(&name) {
                                    frame.explicit_outer.insert(name);
                                }
                            }
                        }
                        continue;
                    }
                    "class_definition" => {
                        if let Some(name_node) = node.child_by_field_name("name") {
                            let name = get_node_text(name_node, self.source);
                            if self.is_valid_ident(&name) {
                                frame.locals.insert(name);
                            }
                        }
                        continue;
                    }
                    "assignment" | "augmented_assignment" => {
                        if let Some(left) = node.child_by_field_name("left") {
                            self.collect_pattern_idents(left, &mut frame.locals);
                        }
                        if let Some(right) = node.child_by_field_name("right") {
                            worklist.push(right);
                        }
                        continue;
                    }
                    "for_statement" | "for_in_clause" => {
                        if let Some(left) = node.child_by_field_name("left") {
                            self.collect_pattern_idents(left, &mut frame.locals);
                        }
                    }
                    "as_pattern" => {
                        if let Some(alias) = node.child_by_field_name("alias") {
                            self.collect_pattern_idents(alias, &mut frame.locals);
                        }
                    }
                    "named_expression" => {
                        if let Some(name) = node.child_by_field_name("name") {
                            self.collect_pattern_idents(name, &mut frame.locals);
                        }
                    }
                    _ => {}
                },
                "go" => match node.kind() {
                    "parameter_declaration" | "variadic_parameter_declaration" => {
                        let mut cursor = node.walk();
                        for name_node in node.children_by_field_name("name", &mut cursor) {
                            let name = get_node_text(name_node, self.source);
                            if self.is_valid_ident(&name) && !Self::is_blank_ident(&name) {
                                frame.locals.insert(name);
                            }
                        }
                        continue;
                    }
                    "short_var_declaration" => {
                        if let Some(left) = node.child_by_field_name("left") {
                            self.collect_pattern_idents(left, &mut frame.locals);
                        }
                    }
                    "var_spec" | "const_spec" => {
                        let mut cursor = node.walk();
                        for name_node in node.children_by_field_name("name", &mut cursor) {
                            let name = get_node_text(name_node, self.source);
                            if self.is_valid_ident(&name) && !Self::is_blank_ident(&name) {
                                frame.locals.insert(name);
                            }
                        }
                    }
                    "range_clause" => {
                        let is_decl = {
                            let mut cursor = node.walk();
                            let found = node.children(&mut cursor).any(|c| c.kind() == ":=");
                            found
                        };
                        if is_decl {
                            if let Some(left) = node.child_by_field_name("left") {
                                self.collect_pattern_idents(left, &mut frame.locals);
                            }
                        }
                    }
                    "type_switch_statement" => {
                        if let Some(alias) = node.child_by_field_name("alias") {
                            self.collect_pattern_idents(alias, &mut frame.locals);
                        }
                    }
                    _ => {}
                },
                "typescript" | "tsx" => match node.kind() {
                    "formal_parameters" => {
                        self.collect_pattern_idents(node, &mut frame.locals);
                        continue;
                    }
                    "variable_declarator" => {
                        if let Some(name_node) = node.child_by_field_name("name") {
                            self.collect_pattern_idents(name_node, &mut frame.locals);
                        }
                    }
                    "catch_clause" => {
                        if let Some(param) = node.child_by_field_name("parameter") {
                            self.collect_pattern_idents(param, &mut frame.locals);
                        }
                    }
                    "class_declaration" => {
                        if let Some(name_node) = node.child_by_field_name("name") {
                            let name = get_node_text(name_node, self.source);
                            if self.is_valid_ident(&name) {
                                frame.locals.insert(name);
                            }
                        }
                        continue;
                    }
                    _ => {}
                },
                "rust" => match node.kind() {
                    "parameters" | "closure_parameters" => {
                        self.collect_pattern_idents(node, &mut frame.locals);
                        continue;
                    }
                    "let_declaration" | "for_expression" | "let_condition" => {
                        if let Some(pat) = node.child_by_field_name("pattern") {
                            self.collect_pattern_idents(pat, &mut frame.locals);
                        }
                    }
                    "match_pattern" => {
                        if let Some(first) = node.named_child(0) {
                            self.collect_pattern_idents(first, &mut frame.locals);
                        }
                    }
                    _ => {}
                },
                _ => {}
            }

            push_children_reversed(node, &mut cursor, &mut worklist);
        }

        // Single-parameter arrow function `x => ...` has `parameter` field directly.
        if matches!(self.lang, "typescript" | "tsx") && callable.kind() == "arrow_function" {
            if let Some(param) = callable.child_by_field_name("parameter") {
                self.collect_pattern_idents(param, &mut frame.locals);
            }
        }

        // In Python, `global x` / `nonlocal x` applies to the entire function
        // body regardless of statement order.
        if self.lang == "python" && !frame.explicit_outer.is_empty() {
            frame
                .locals
                .retain(|name| !frame.explicit_outer.contains(name));
        }

        frame
    }

    fn annotate_existing(
        &self,
        span: (usize, usize),
        mode: AccessMode,
        extraction: &mut Extraction,
    ) -> bool {
        let Some(indices) = self.name_spans.get(&span) else {
            return false;
        };
        for &idx in indices {
            if let Some(reference) = extraction.references.get_mut(idx) {
                reference.access_mode = Some(merge_access_mode(reference.access_mode, mode));
            }
        }
        true
    }

    fn emit_recovered(&mut self, node: Node, mode: AccessMode, extraction: &mut Extraction) {
        let span = node_span(node);
        let key = (span.start_byte, span.end_byte);
        if self.annotate_existing(key, mode, extraction) {
            return;
        }
        if self.callee_spans.contains(&key) {
            return;
        }
        let name = get_node_text(node, self.source);
        if !self.is_valid_ident(&name) || Self::is_blank_ident(&name) {
            return;
        }
        let idx = extraction.references.len();
        extraction.references.push(ExtractedReference {
            name,
            kind: ReferenceKind::Name,
            span,
            enclosing_symbol: enclosing_emitted_symbol_for(
                node,
                self.source,
                self.lang,
                self.file_symbol_name,
            ),
            assigned_to: None,
            receiver_expr: member_access_receiver(node, self.source),
            access_mode: Some(mode),
        });
        self.name_spans.entry(key).or_default().push(idx);
        self.recovered += 1;
    }

    /// Classify a write / read-write target node (LHS of assignment, compound
    /// assignment, update/inc/dec, or Rust `&mut`).
    fn classify_target(&mut self, root: Node, mode: AccessMode, extraction: &mut Extraction) {
        let mut stack: Vec<(Node, AccessMode, usize)> = vec![(root, mode, 0)];
        while let Some((node, cur_mode, depth)) = stack.pop() {
            if self.check_deadline() {
                return;
            }
            if depth >= TYPE_NESTING_MAX_DEPTH {
                self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                continue;
            }
            match node.kind() {
                "ERROR" => {
                    self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                }
                "parenthesized_expression"
                | "non_null_expression"
                | "as_expression"
                | "type_assertion" => {
                    if let Some(inner) = node
                        .child_by_field_name("expression")
                        .or_else(|| node.named_child(0))
                    {
                        stack.push((inner, cur_mode, depth + 1));
                    } else {
                        self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                    }
                }
                // Member / field accesses across the four priority language families
                "attribute" => {
                    if let Some(member) = node.child_by_field_name("attribute") {
                        let key = (member.start_byte(), member.end_byte());
                        self.handled_target_spans.insert(key);
                        self.emit_recovered(member, cur_mode, extraction);
                    } else {
                        self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                    }
                }
                "field_expression" => {
                    if let Some(member) = node.child_by_field_name("field") {
                        let key = (member.start_byte(), member.end_byte());
                        self.handled_target_spans.insert(key);
                        self.emit_recovered(member, cur_mode, extraction);
                    } else {
                        self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                    }
                }
                "selector_expression" => {
                    if let Some(member) = node.child_by_field_name("field") {
                        let key = (member.start_byte(), member.end_byte());
                        self.handled_target_spans.insert(key);
                        self.emit_recovered(member, cur_mode, extraction);
                    } else {
                        self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                    }
                }
                "member_expression" => {
                    if let Some(member) = node.child_by_field_name("property") {
                        let key = (member.start_byte(), member.end_byte());
                        self.handled_target_spans.insert(key);
                        self.emit_recovered(member, cur_mode, extraction);
                    } else {
                        self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                    }
                }
                // Bare identifier targets
                "identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern" => {
                    let key = (node.start_byte(), node.end_byte());
                    self.handled_target_spans.insert(key);
                    if self.annotate_existing(key, cur_mode, extraction) {
                        continue;
                    }
                    let name = get_node_text(node, self.source);
                    if Self::is_blank_ident(&name) || !self.is_valid_ident(&name) {
                        continue;
                    }
                    // Do not emit a self-reference on the initial module-level
                    // declaration `COUNTER = 0` in Python.
                    if self.lang == "python"
                        && self.scopes.is_empty()
                        && cur_mode == AccessMode::Write
                        && self
                            .module_var_decl_starts
                            .contains(&(name.clone(), node.start_byte()))
                    {
                        continue;
                    }
                    if self.can_recover_outer_write(&name) {
                        self.emit_recovered(node, cur_mode, extraction);
                    }
                }
                // Destructuring containers
                "pattern_list" | "tuple_pattern" | "list_pattern" | "array_pattern"
                | "object_pattern" | "expression_list" | "tuple_expression" | "rest_pattern"
                | "list_splat_pattern" | "spread_element" => {
                    let mut cursor = node.walk();
                    let children: Vec<Node> = node.named_children(&mut cursor).collect();
                    for child in children.into_iter().rev() {
                        stack.push((child, cur_mode, depth + 1));
                    }
                }
                "pair_pattern" => {
                    if let Some(value) = node.child_by_field_name("value") {
                        stack.push((value, cur_mode, depth + 1));
                    }
                }
                "assignment_pattern" | "object_assignment_pattern" => {
                    if let Some(left) = node.child_by_field_name("left") {
                        stack.push((left, cur_mode, depth + 1));
                    }
                }
                "struct_expression" if self.lang == "rust" => {
                    if let Some(body) = node.child_by_field_name("body") {
                        let mut cursor = body.walk();
                        for child in body.named_children(&mut cursor) {
                            match child.kind() {
                                "field_initializer" => {
                                    if let Some(value) = child.child_by_field_name("value") {
                                        stack.push((value, cur_mode, depth + 1));
                                    }
                                }
                                "shorthand_field_initializer" => {
                                    if let Some(ident) = child.named_child(0) {
                                        stack.push((ident, cur_mode, depth + 1));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                // Subscript / index mutations (`arr[i] = v`, `self.items[i] += 1`)
                "subscript" => {
                    if let Some(value) = node.child_by_field_name("value") {
                        stack.push((value, AccessMode::ReadWrite, depth + 1));
                    } else {
                        self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                    }
                }
                "subscript_expression" => {
                    if let Some(obj) = node.child_by_field_name("object") {
                        stack.push((obj, AccessMode::ReadWrite, depth + 1));
                    } else {
                        self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                    }
                }
                "index_expression" => {
                    let base = node
                        .child_by_field_name("operand")
                        .or_else(|| node.named_child(0));
                    if let Some(base) = base {
                        stack.push((base, AccessMode::ReadWrite, depth + 1));
                    } else {
                        self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                    }
                }
                // Dereference target (`*ptr = v`)
                "unary_expression" => {
                    let is_deref = node
                        .child_by_field_name("operator")
                        .map(|op| get_node_text(op, self.source) == "*")
                        .unwrap_or_else(|| {
                            get_node_text(node, self.source)
                                .trim_start()
                                .starts_with('*')
                        });
                    if is_deref {
                        let operand = node
                            .child_by_field_name("operand")
                            .or_else(|| node.named_child(0));
                        if let Some(operand) = operand {
                            stack.push((operand, AccessMode::ReadWrite, depth + 1));
                        } else {
                            self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                        }
                    } else {
                        self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                    }
                }
                // Any other opaque target (e.g. `*get_ptr() = 1`, `get_arr()[0] = 1`)
                _ => {
                    self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                }
            }
        }
    }

    fn go_assignment_mode(&self, node: Node) -> AccessMode {
        if let Some(op) = node.child_by_field_name("operator") {
            return if get_node_text(op, self.source).trim() == "=" {
                AccessMode::Write
            } else {
                AccessMode::ReadWrite
            };
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if !child.is_named() {
                let text = get_node_text(child, self.source);
                if text == "=" {
                    return AccessMode::Write;
                }
                if text.ends_with('=') {
                    return AccessMode::ReadWrite;
                }
            }
        }
        AccessMode::Write
    }

    fn rust_ref_is_mutable(&self, node: Node) -> bool {
        let mut cursor = node.walk();
        let found = node
            .children(&mut cursor)
            .any(|child| child.kind() == "mutable_specifier");
        found
    }

    fn walk_and_classify(&mut self, root: Node, extraction: &mut Extraction) {
        let mut stack = vec![WalkEvent::Enter {
            node: root,
            in_error: root.kind() == "ERROR",
        }];

        while let Some(event) = stack.pop() {
            if self.check_deadline() {
                return;
            }
            match event {
                WalkEvent::ExitScope => {
                    self.scopes.pop();
                }
                WalkEvent::Enter { node, in_error } => {
                    let node_in_error = in_error || node.kind() == "ERROR";

                    if self.is_callable_kind(node.kind()) {
                        let frame = self.build_scope_frame(node);
                        if self.timed_out {
                            return;
                        }
                        self.scopes.push(frame);
                        stack.push(WalkEvent::ExitScope);
                    }

                    // 1. Mutation / assignment / borrow sites (when not inside ERROR)
                    if !node_in_error {
                        self.handle_mutation_node(node, extraction);
                    }

                    // 2. Identifier / member value-position reads & shadowed global read recovery
                    if !node_in_error
                        && matches!(
                            node.kind(),
                            "identifier"
                                | "shorthand_property_identifier"
                                | "property_identifier"
                                | "field_identifier"
                        )
                    {
                        self.handle_value_identifier(node, extraction);
                    }

                    // Push children in document order
                    let mark = stack.len();
                    let mut cursor = node.walk();
                    if cursor.goto_first_child() {
                        loop {
                            let child = cursor.node();
                            stack.push(WalkEvent::Enter {
                                node: child,
                                in_error: node_in_error,
                            });
                            if !cursor.goto_next_sibling() {
                                break;
                            }
                        }
                    }
                    stack[mark..].reverse();
                }
            }
        }
    }

    fn handle_mutation_node(&mut self, node: Node, extraction: &mut Extraction) {
        match (self.lang, node.kind()) {
            // Python
            ("python", "assignment") => {
                // Only actual assignments with a RHS value (skip bare type annotations `x: int`).
                if node.child_by_field_name("right").is_some() {
                    if let Some(left) = node.child_by_field_name("left") {
                        self.classify_target(left, AccessMode::Write, extraction);
                    }
                }
            }
            ("python", "augmented_assignment") => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.classify_target(left, AccessMode::ReadWrite, extraction);
                }
            }
            // Go
            ("go", "assignment_statement") => {
                let mode = self.go_assignment_mode(node);
                if let Some(left) = node.child_by_field_name("left") {
                    self.classify_target(left, mode, extraction);
                }
            }
            ("go", "inc_statement" | "dec_statement") => {
                if let Some(operand) = node.named_child(0) {
                    self.classify_target(operand, AccessMode::ReadWrite, extraction);
                } else {
                    self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                }
            }
            // TypeScript & TSX
            ("typescript" | "tsx", "assignment_expression") => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.classify_target(left, AccessMode::Write, extraction);
                }
            }
            ("typescript" | "tsx", "augmented_assignment_expression") => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.classify_target(left, AccessMode::ReadWrite, extraction);
                }
            }
            ("typescript" | "tsx", "update_expression") => {
                if let Some(arg) = node
                    .child_by_field_name("argument")
                    .or_else(|| node.named_child(0))
                {
                    self.classify_target(arg, AccessMode::ReadWrite, extraction);
                } else {
                    self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                }
            }
            // Rust
            ("rust", "assignment_expression") => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.classify_target(left, AccessMode::Write, extraction);
                }
            }
            ("rust", "compound_assignment_expr") => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.classify_target(left, AccessMode::ReadWrite, extraction);
                }
            }
            ("rust", "reference_expression") if self.rust_ref_is_mutable(node) => {
                if let Some(value) = node.child_by_field_name("value") {
                    self.classify_target(value, AccessMode::ReadWrite, extraction);
                } else {
                    self.unrecorded_sites = self.unrecorded_sites.saturating_add(1);
                }
            }
            _ => {}
        }
    }

    fn handle_value_identifier(&mut self, node: Node, extraction: &mut Extraction) {
        let key = (node.start_byte(), node.end_byte());
        if self.handled_target_spans.contains(&key) {
            return;
        }
        // If the main walk already emitted a `ReferenceKind::Name` at this span,
        // verify it is in a value position (not already tagged Write/ReadWrite)
        // and stamp `AccessMode::Read`.
        if self.name_spans.contains_key(&key) {
            self.annotate_existing(key, AccessMode::Read, extraction);
            return;
        }
        // Otherwise, check whether this is a shadowed read of a Python
        // `global`/`nonlocal` or Go/TS/TSX/Rust module-level binding that the
        // main walk dropped because `collect_non_symbol_locals` shadowed it on
        // write.
        if node.kind() != "identifier" || self.callee_spans.contains(&key) {
            return;
        }
        if member_access_receiver(node, self.source).is_some() {
            return;
        }
        let name = get_node_text(node, self.source);
        if !self.is_valid_ident(&name) || Self::is_blank_ident(&name) {
            return;
        }
        if !self.can_recover_outer_read(&name) {
            return;
        }
        if !self.is_recoverable_value_read(node) {
            return;
        }
        self.emit_recovered(node, AccessMode::Read, extraction);
    }

    fn is_recoverable_value_read(&self, node: Node) -> bool {
        if let Some(parent) = bounded_parent(node) {
            if matches!(
                parent.kind(),
                "global_statement"
                    | "nonlocal_statement"
                    | "keyword_argument"
                    | "keyed_element"
                    | "pair"
                    | "pair_pattern"
                    | "field_initializer"
                    | "shorthand_field_initializer"
                    | "type_annotation"
                    | "generic_type"
            ) {
                // In `keyword_argument` (`f(k=COUNTER)`), `pair`, and
                // `field_initializer`, `value` IS a read while the key/name is not.
                if matches!(
                    parent.kind(),
                    "keyword_argument" | "pair" | "field_initializer"
                ) {
                    if !field_contains(parent, "value", node) {
                        return false;
                    }
                } else {
                    return false;
                }
            }
        }
        if is_argument_label(node)
            || name_field_holds_a_use(node)
            || is_defining_name(node)
            || is_inside_import_or_export(node)
            || is_call_callee(node)
            || rust_macro_member_name(node, self.lang)
        {
            return false;
        }
        if self.lang == "python"
            && (python_identifier_is_type_annotation(node)
                || python_isinstance_type_argument(node, self.source))
        {
            return false;
        }
        if self.lang == "go" && go_struct_literal_field_key(node, self.source) {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_deadline_leaves_access_mode_none_and_records_unrecorded_sites() {
        let source = "fn f(s: &mut S) { s.x = 1; s.x += 2; let _ = s.x; }";
        let (_, language) = grammar_for("rust").expect("rust grammar");
        let mut parser = Parser::new();
        parser.set_language(&language).expect("set rust language");
        let tree = parser.parse(source, None).expect("parse rust");

        let mut extraction = extract_treesitter("src/deadline.rs", "rust", source);
        // Reset access metadata as if the pass has not run yet.
        for reference in &mut extraction.references {
            reference.access_mode = None;
        }
        extraction.unrecorded_access_sites = None;
        extraction.diagnostics.clear();

        let expired = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(std::time::Instant::now);
        run(
            tree.root_node(),
            source,
            "rust",
            "src/deadline.rs",
            &mut extraction,
            expired,
        );

        let name_count = extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Name)
            .count();
        assert!(name_count > 0);
        assert!(extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Name)
            .all(|r| r.access_mode.is_none()));
        assert_eq!(extraction.unrecorded_access_sites, Some(name_count as u32));
        assert!(extraction
            .diagnostics
            .iter()
            .any(|d| d.contains("access site(s) could not be classified")));
    }
}
