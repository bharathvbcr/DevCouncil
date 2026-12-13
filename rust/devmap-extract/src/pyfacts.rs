//! Python facts (extract-v98+): the one seam every Python-only fact is emitted
//! through.
//!
//! `treesitter::entry` makes exactly one call, [`collect`], for every file; it
//! answers for Python and returns an empty [`PyFacts`] for the rest.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use tree_sitter::Node;

use crate::model::{DynamicDispatch, ExtractedSymbol, PythonExtraFacts};
fn get_node_text(node: Node, source: &str) -> String {
    node.utf8_text(source.as_bytes()).unwrap_or("").to_string()
}

/// What [`collect`] hands back, one field per `Extraction` field it fills.
#[derive(Debug, Default)]
pub(crate) struct PyFacts {
    pub(crate) dynamic_dispatch: Vec<DynamicDispatch>,
    pub(crate) extra: Option<PythonExtraFacts>,
}

/// The Python facts of one parsed file.
pub(crate) fn collect(
    root: Node,
    source: &str,
    lang: &str,
    symbols: &[ExtractedSymbol],
    deadline: Instant,
) -> PyFacts {
    if lang != "python" {
        return PyFacts::default();
    }

    // Build lookup from function start_byte -> qualified_name from emitted symbols.
    let mut fn_by_start: BTreeMap<usize, String> = BTreeMap::new();
    for sym in symbols {
        if matches!(
            sym.kind,
            crate::model::SymbolKind::Function | crate::model::SymbolKind::Method
        ) {
            fn_by_start.insert(sym.span.start_byte, sym.qualified_name.clone());
        }
    }

    let has_pytest_import = file_imports_pytest(root, source);
    let mut extra = PythonExtraFacts::default();

    let mut stack = vec![root];
    let mut steps = 0usize;
    while let Some(node) = stack.pop() {
        steps += 1;
        if steps.is_multiple_of(512) && Instant::now() >= deadline {
            break;
        }
        if node.kind() == "function_definition" {
            if let Some(qname) = fn_qualified_name(node, &fn_by_start) {
                collect_safe_local_import_aliases(node, source, &qname, &mut extra);
                collect_pytest_decorators(node, source, &qname, has_pytest_import, &mut extra);
                collect_return_facts(node, source, &qname, &mut extra);
            }
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            stack.push(child);
        }
    }

    extra.safe_local_import_aliases.sort();
    extra.safe_local_import_aliases.dedup();
    extra.pytest_fixtures.sort();
    extra.pytest_fixtures.dedup();
    extra.parametrized_params.sort();
    extra.parametrized_params.dedup();
    extra.inferred_returns.sort();
    extra.inferred_returns.dedup();
    extra.tuple_returns.sort();
    extra.tuple_returns.dedup();

    let has_any = !extra.safe_local_import_aliases.is_empty()
        || !extra.pytest_fixtures.is_empty()
        || !extra.parametrized_params.is_empty()
        || !extra.inferred_returns.is_empty()
        || !extra.tuple_returns.is_empty();

    PyFacts {
        dynamic_dispatch: Vec::new(),
        extra: has_any.then_some(extra),
    }
}

fn fn_qualified_name(func: Node, fn_by_start: &BTreeMap<usize, String>) -> Option<String> {
    if let Some(q) = fn_by_start.get(&func.start_byte()) {
        return Some(q.clone());
    }
    if let Some(parent) = func.parent() {
        if parent.kind() == "decorated_definition" {
            if let Some(q) = fn_by_start.get(&parent.start_byte()) {
                return Some(q.clone());
            }
        }
    }
    None
}

fn file_imports_pytest(root: Node, source: &str) -> bool {
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        match child.kind() {
            "import_statement" => {
                let text = get_node_text(child, source);
                if text
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|tok| tok == "pytest")
                {
                    return true;
                }
            }
            "import_from_statement" => {
                if let Some(module) = child.child_by_field_name("module_name") {
                    if get_node_text(module, source) == "pytest" {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// Collects unconditional, non-rebound function-local import aliases (`from . import m as cr`).
fn collect_safe_local_import_aliases(
    func: Node,
    source: &str,
    qname: &str,
    extra: &mut PythonExtraFacts,
) {
    let Some(body) = func.child_by_field_name("body") else {
        return;
    };

    let mut non_import_bound: BTreeSet<String> = BTreeSet::new();
    // Parameters bind names.
    if let Some(params) = func.child_by_field_name("parameters") {
        collect_python_pattern_names(params, source, &mut non_import_bound);
    }

    // Track imports: alias -> (count, top_level_start_byte_if_unconditional)
    let mut imports: BTreeMap<String, (usize, Option<usize>)> = BTreeMap::new();

    // Walk statements inside `func` body, stopping at nested function/class/lambda/comprehension.
    let mut work: Vec<(Node, bool)> = Vec::new();
    let mut cursor = body.walk();
    for stmt in body.named_children(&mut cursor) {
        work.push((stmt, true));
    }
    while let Some((node, is_top_level)) = work.pop() {
        match node.kind() {
            "function_definition" => {
                if let Some(n) = node.child_by_field_name("name") {
                    non_import_bound.insert(get_node_text(n, source));
                }
                continue;
            }
            "class_definition" => {
                if let Some(n) = node.child_by_field_name("name") {
                    non_import_bound.insert(get_node_text(n, source));
                }
                continue;
            }
            "lambda" => {
                if let Some(params) = node.child_by_field_name("parameters") {
                    collect_python_pattern_names(params, source, &mut non_import_bound);
                }
                continue;
            }
            "for_in_clause" => {
                if let Some(left) = node.child_by_field_name("left") {
                    collect_python_target_names(left, source, &mut non_import_bound);
                }
            }
            "import_statement" | "import_from_statement" => {
                let mut aliases = Vec::new();
                collect_python_import_local_names(node, source, &mut aliases);
                for alias in aliases {
                    let entry = imports.entry(alias).or_insert((0, None));
                    entry.0 += 1;
                    if is_top_level && entry.0 == 1 {
                        entry.1 = Some(node.start_byte());
                    } else {
                        entry.1 = None;
                    }
                }
                continue;
            }
            "assignment" => {
                if let Some(left) = node.child_by_field_name("left") {
                    collect_python_target_names(left, source, &mut non_import_bound);
                }
            }
            "augmented_assignment" => {
                if let Some(left) = node.child_by_field_name("left") {
                    collect_python_target_names(left, source, &mut non_import_bound);
                }
            }
            "named_expression" => {
                if let Some(name) = node.child_by_field_name("name") {
                    collect_python_target_names(name, source, &mut non_import_bound);
                }
            }
            "for_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    collect_python_target_names(left, source, &mut non_import_bound);
                }
            }
            "with_item" => {
                if let Some(value) = node.child_by_field_name("value") {
                    if value.kind() == "as_pattern" {
                        if let Some(alias) = value.child_by_field_name("alias") {
                            collect_python_target_names(alias, source, &mut non_import_bound);
                        }
                    }
                }
            }
            "as_pattern" => {
                if let Some(alias) = node.child_by_field_name("alias") {
                    collect_python_target_names(alias, source, &mut non_import_bound);
                }
            }
            "except_clause" => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    if child.kind() == "as_pattern" {
                        if let Some(alias) = child.child_by_field_name("alias") {
                            collect_python_target_names(alias, source, &mut non_import_bound);
                        }
                    }
                }
            }
            "delete_statement" | "global_statement" | "nonlocal_statement" => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    collect_python_target_names(child, source, &mut non_import_bound);
                }
            }
            "case_clause" => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    if child.kind() == "case_pattern" {
                        collect_python_pattern_names(child, source, &mut non_import_bound);
                    }
                }
            }
            _ => {}
        }

        let child_top_level = is_top_level
            && !matches!(
                node.kind(),
                "if_statement"
                    | "try_statement"
                    | "for_statement"
                    | "while_statement"
                    | "with_statement"
                    | "match_statement"
                    | "elif_clause"
                    | "else_clause"
                    | "except_clause"
                    | "finally_clause"
                    | "case_clause"
            );
        let mut c = node.walk();
        for child in node.named_children(&mut c) {
            work.push((child, child_top_level));
        }
    }

    for (alias, (count, start_byte)) in imports {
        if count == 1 && !non_import_bound.contains(&alias) {
            if let Some(start) = start_byte {
                extra
                    .safe_local_import_aliases
                    .push((qname.to_string(), alias, start));
            }
        }
    }
}

fn collect_python_import_local_names(node: Node, source: &str, out: &mut Vec<String>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "aliased_import" => {
                if let Some(alias) = child.child_by_field_name("alias") {
                    out.push(get_node_text(alias, source));
                }
            }
            "dotted_name" => {
                if node.kind() == "import_from_statement"
                    && node
                        .child_by_field_name("module_name")
                        .is_some_and(|m| m.id() == child.id())
                {
                    continue;
                }
                let text = get_node_text(child, source);
                let local = if node.kind() == "import_statement" {
                    text.split('.').next().unwrap_or(&text)
                } else {
                    text.rsplit('.').next().unwrap_or(&text)
                };
                if !local.is_empty() {
                    out.push(local.to_string());
                }
            }
            _ => {}
        }
    }
}

fn collect_python_target_names(node: Node, source: &str, out: &mut BTreeSet<String>) {
    match node.kind() {
        "identifier" => {
            let name = get_node_text(node, source);
            if !name.is_empty() && name != "_" {
                out.insert(name);
            }
        }
        "attribute" | "subscript" => {
            // `x.y = 1` or `x[0] = 1` mutates `x`, does not rebind `x`.
        }
        _ => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_python_target_names(child, source, out);
            }
        }
    }
}

fn collect_python_pattern_names(node: Node, source: &str, out: &mut BTreeSet<String>) {
    match node.kind() {
        "identifier" => {
            let name = get_node_text(node, source);
            if !name.is_empty() && name != "_" {
                out.insert(name);
            }
        }
        "typed_parameter" | "default_parameter" | "typed_default_parameter" => {
            if let Some(name) = node.child_by_field_name("name") {
                collect_python_pattern_names(name, source, out);
            } else if let Some(first) = node.named_child(0) {
                collect_python_pattern_names(first, source, out);
            }
        }
        _ => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_python_pattern_names(child, source, out);
            }
        }
    }
}

/// Collects `@pytest.fixture` and `@pytest.mark.parametrize(...)` decorators.
fn collect_pytest_decorators(
    func: Node,
    source: &str,
    qname: &str,
    has_pytest_import: bool,
    extra: &mut PythonExtraFacts,
) {
    let Some(parent) = func.parent().filter(|p| p.kind() == "decorated_definition") else {
        return;
    };
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        if child.kind() != "decorator" {
            continue;
        }
        let text = get_node_text(child, source);
        let head = text.trim().trim_start_matches('@').trim();
        if has_pytest_import
            && (head == "pytest.fixture"
                || head.starts_with("pytest.fixture(")
                || head == "fixture"
                || head.starts_with("fixture("))
        {
            extra.pytest_fixtures.push(qname.to_string());
        }
        if head.contains("parametrize(") {
            // Find the call node inside the decorator and read its first argument.
            if let Some(call) = find_first_kind(child, "call") {
                if let Some(args) = call.child_by_field_name("arguments") {
                    if let Some(first_arg) = args.named_child(0) {
                        for param in extract_parametrize_names(first_arg, source) {
                            extra.parametrized_params.push((qname.to_string(), param));
                        }
                    }
                }
            }
        }
    }
}

fn find_first_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    if node.kind() == kind {
        return Some(node);
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(found) = find_first_kind(child, kind) {
            return Some(found);
        }
    }
    None
}

fn extract_parametrize_names(node: Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    match node.kind() {
        "string" => {
            let raw = get_node_text(node, source);
            let stripped = raw.trim().trim_matches(|c| c == '"' || c == '\'');
            for part in stripped.split(',') {
                let p = part.trim();
                if !p.is_empty() {
                    out.push(p.to_string());
                }
            }
        }
        "list" | "tuple" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "string" {
                    let raw = get_node_text(child, source);
                    let stripped = raw.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                    if !stripped.is_empty() {
                        out.push(stripped.to_string());
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Collects unannotated single-call returns (`return make_engine()`) and
/// tuple-of-constructed-locals returns (`table = ZqTable(); return table, other`).
fn collect_return_facts(func: Node, source: &str, qname: &str, extra: &mut PythonExtraFacts) {
    // Only for unannotated functions.
    if func.child_by_field_name("return_type").is_some() {
        return;
    }
    let Some(body) = func.child_by_field_name("body") else {
        return;
    };

    // Collect unambiguous local `x = Callee(...)` assignments in `func`'s body.
    let mut local_calls: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut returns: Vec<Node> = Vec::new();
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "function_definition" | "class_definition" | "lambda" => continue,
            "return_statement" => {
                returns.push(node);
                continue;
            }
            "assignment" => {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    if left.kind() == "identifier" {
                        let name = get_node_text(left, source);
                        let callee = bare_call_name(right, source);
                        match local_calls.entry(name) {
                            std::collections::btree_map::Entry::Vacant(slot) => {
                                slot.insert(callee);
                            }
                            std::collections::btree_map::Entry::Occupied(mut slot) => {
                                if *slot.get() != callee {
                                    slot.insert(None);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            stack.push(child);
        }
    }

    if returns.is_empty() {
        return;
    }

    // 1. Single bare-call return (`return make_engine()`, `return Engine(5)`).
    let mut single_callee: Option<String> = None;
    let mut single_ok = true;
    for ret in &returns {
        let Some(expr) = ret.named_child(0) else {
            single_ok = false;
            break;
        };
        let callee = bare_call_name(expr, source).or_else(|| {
            (expr.kind() == "identifier")
                .then(|| {
                    local_calls
                        .get(&get_node_text(expr, source))
                        .cloned()
                        .flatten()
                })
                .flatten()
        });
        match (&single_callee, callee) {
            (None, Some(c)) => single_callee = Some(c),
            (Some(prev), Some(c)) if *prev == c => {}
            _ => {
                single_ok = false;
                break;
            }
        }
    }
    if single_ok {
        if let Some(callee) = single_callee {
            extra.inferred_returns.push((qname.to_string(), callee));
            return;
        }
    }

    // 2. Tuple return (`return table, other` or `return (table, other)`).
    let mut tuple_types: Option<Vec<Option<String>>> = None;
    let mut tuple_ok = true;
    for ret in &returns {
        let Some(expr) = ret.named_child(0) else {
            tuple_ok = false;
            break;
        };
        if !matches!(expr.kind(), "expression_list" | "tuple") {
            tuple_ok = false;
            break;
        }
        let mut elems = Vec::new();
        let mut c = expr.walk();
        for elem in expr.named_children(&mut c) {
            let ty = bare_call_name(elem, source).or_else(|| {
                (elem.kind() == "identifier")
                    .then(|| {
                        local_calls
                            .get(&get_node_text(elem, source))
                            .cloned()
                            .flatten()
                    })
                    .flatten()
            });
            elems.push(ty);
        }
        if elems.len() < 2 {
            tuple_ok = false;
            break;
        }
        match &tuple_types {
            None => tuple_types = Some(elems),
            Some(prev) if *prev == elems => {}
            _ => {
                tuple_ok = false;
                break;
            }
        }
    }
    if tuple_ok {
        if let Some(elems) = tuple_types {
            if elems.iter().any(Option::is_some) {
                extra.tuple_returns.push((qname.to_string(), elems));
            }
        }
    }
}

fn bare_call_name(node: Node, source: &str) -> Option<String> {
    if node.kind() != "call" {
        return None;
    }
    let func = node.child_by_field_name("function")?;
    if func.kind() == "identifier" {
        let name = get_node_text(func, source);
        (!name.is_empty()).then_some(name)
    } else {
        None
    }
}

/// Returns an initializer hint for a Python local variable `name` inside `scope`
/// when `name` is assigned unambiguously once in `scope` by:
/// - an attribute read (`log = result.loss_log`) -> `"attr_read:result.loss_log"`
/// - a tuple unpack of a bare call (`table, other = unannotated_pair()`) -> `"tuple_elem:0:unannotated_pair"`
pub(crate) fn local_initializer_hint(scope: Node, source: &str, name: &str) -> Option<String> {
    if scope.kind() != "function_definition" {
        return None;
    }
    let body = scope.child_by_field_name("body")?;
    let mut found: Option<String> = None;
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "function_definition" | "class_definition" | "lambda" => continue,
            "assignment" => {
                let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) else {
                    continue;
                };
                // Case 1: `log = result.loss_log`
                if left.kind() == "identifier" && get_node_text(left, source) == name {
                    if right.kind() == "attribute" {
                        if let (Some(obj), Some(attr)) = (
                            right.child_by_field_name("object"),
                            right.child_by_field_name("attribute"),
                        ) {
                            if obj.kind() == "identifier" && attr.kind() == "identifier" {
                                let obj_t = get_node_text(obj, source);
                                let attr_t = get_node_text(attr, source);
                                let hint = format!("attr_read:{obj_t}.{attr_t}");
                                if found.as_ref().is_some_and(|prev| prev != &hint) {
                                    return None;
                                }
                                found = Some(hint);
                                continue;
                            }
                        }
                    }
                    // Assigned something else -> not a single unambiguous hint.
                    return None;
                }
                // Case 2: `table, other = unannotated_pair()`
                if matches!(left.kind(), "pattern_list" | "tuple_pattern") {
                    let mut c = left.walk();
                    let targets: Vec<Node> = left.named_children(&mut c).collect();
                    if let Some(idx) = targets
                        .iter()
                        .position(|t| t.kind() == "identifier" && get_node_text(*t, source) == name)
                    {
                        if let Some(callee) = bare_call_name(right, source) {
                            let hint = format!("tuple_elem:{idx}:{callee}");
                            if found.as_ref().is_some_and(|prev| prev != &hint) {
                                return None;
                            }
                            found = Some(hint);
                            continue;
                        }
                        return None;
                    }
                }
            }
            "augmented_assignment" | "for_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    let mut names = BTreeSet::new();
                    collect_python_target_names(left, source, &mut names);
                    if names.contains(name) {
                        return None;
                    }
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            stack.push(child);
        }
    }
    found
}
