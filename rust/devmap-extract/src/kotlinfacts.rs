//! Kotlin-only semantic facts collected in a single AST pass alongside
//! `pyfacts::collect`:
//!
//! - `lambda_spans` (`kg.H1`): every `lambda_literal` byte span so the bare
//!   implicit-receiver rung resolves inherited members outside lambdas while
//!   abstaining inside lambdas whose receiver is unknown.
//! - `inferred_returns` (`kg.Z4`): expression-body functions with no written
//!   return type (`private fun zqBuild() = ZqService()`).
//! - `fn_lambda_param_types` (`kg.Z2`): function-type parameter lists
//!   (`map: (File) -> T?`) so trailing/argument lambda parameters can be typed.
//! - `type_param_returning_fns` (`kg.Z5`): functions whose return type equals
//!   one of their declared type parameters (`fun <reified T> zqMock(): T`).
//! - `class_arg_returning_fns` (`kg.Z6`): functions whose return type equals a
//!   type parameter `T` carried by a `Class<T>` / `KClass<T>` parameter
//!   (`fun <T> zqEntry(type: Class<T>): T`).

use std::collections::BTreeMap;
use std::time::Instant;

use tree_sitter::Node;

use crate::model::{ExtractedSymbol, KotlinExtraFacts, SymbolKind};

fn get_node_text(node: Node, source: &str) -> String {
    node.utf8_text(source.as_bytes()).unwrap_or("").to_string()
}

/// Collects Kotlin-only semantic facts for one parsed file.
pub(crate) fn collect(
    root: Node,
    source: &str,
    lang: &str,
    symbols: &[ExtractedSymbol],
    deadline: Instant,
) -> Option<KotlinExtraFacts> {
    if lang != "kotlin" {
        return None;
    }

    let mut fn_by_start: BTreeMap<usize, (&str, Option<&str>)> = BTreeMap::new();
    for sym in symbols {
        if matches!(sym.kind, SymbolKind::Function | SymbolKind::Method) {
            fn_by_start.insert(
                sym.span.start_byte,
                (sym.qualified_name.as_str(), sym.return_type.as_deref()),
            );
        }
    }

    let mut extra = KotlinExtraFacts::default();
    let mut stack = vec![root];
    let mut steps = 0usize;
    while let Some(node) = stack.pop() {
        steps += 1;
        if steps.is_multiple_of(512) && Instant::now() >= deadline {
            break;
        }
        match node.kind() {
            "lambda_literal" => {
                extra
                    .lambda_spans
                    .push((node.start_byte(), node.end_byte()));
            }
            "function_declaration" => {
                if let Some((qname, written_ret)) = fn_by_start.get(&node.start_byte()).copied() {
                    collect_function_facts(node, source, qname, written_ret, &mut extra);
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            stack.push(child);
        }
    }

    extra.lambda_spans.sort();
    extra.lambda_spans.dedup();
    extra.inferred_returns.sort();
    extra.inferred_returns.dedup();
    extra.fn_lambda_param_types.sort();
    extra.fn_lambda_param_types.dedup();
    extra.type_param_returning_fns.sort();
    extra.type_param_returning_fns.dedup();
    extra.class_arg_returning_fns.sort();
    extra.class_arg_returning_fns.dedup();
    extra.private_methods.sort();
    extra.private_methods.dedup();

    let has_any = !extra.lambda_spans.is_empty()
        || !extra.inferred_returns.is_empty()
        || !extra.fn_lambda_param_types.is_empty()
        || !extra.type_param_returning_fns.is_empty()
        || !extra.class_arg_returning_fns.is_empty()
        || !extra.private_methods.is_empty();
    has_any.then_some(extra)
}

fn collect_function_facts(
    func: Node,
    source: &str,
    qname: &str,
    written_ret: Option<&str>,
    extra: &mut KotlinExtraFacts,
) {
    // 1. Record `private` visibility so subclasses never inherit private methods.
    if has_private_modifier(func, source) {
        extra.private_methods.push(qname.to_string());
    }

    // 2. Expression-body return inference when no explicit return type was written (`kg.Z4`).
    if written_ret.is_none() {
        if let Some(callee) = expression_body_callee(func, source) {
            extra.inferred_returns.push((qname.to_string(), callee));
        }
    }

    // 2. Type parameters (`fun <reified T> zqMock(): T` / `fun <T> zqEntry(type: Class<T>): T`).
    let tparams = extract_type_parameters(func, source);
    let ret_clean = written_ret.map(|r| r.trim().trim_end_matches('?').trim());
    let ret_tparam: Option<(usize, &str)> = ret_clean.and_then(|ret| {
        tparams
            .iter()
            .position(|tp| tp == ret)
            .map(|idx| (idx, tparams[idx].as_str()))
    });
    if let Some((idx, _)) = ret_tparam {
        extra
            .type_param_returning_fns
            .push((qname.to_string(), idx));
    }

    // 3. Function value parameters: inspect for function-type params (`kg.Z2`)
    //    and `Class<T>` / `KClass<T>` params (`kg.Z6`).
    let mut cursor = func.walk();
    for child in func.named_children(&mut cursor) {
        if child.kind() == "function_value_parameters" {
            let mut pcursor = child.walk();
            let mut param_idx = 0usize;
            for param in child.named_children(&mut pcursor) {
                if param.kind() != "parameter" {
                    continue;
                }
                if let Some(fn_param_types) = extract_function_type_param_types(param, source) {
                    if fn_param_types.iter().any(|t| t.is_some()) {
                        extra.fn_lambda_param_types.push((
                            qname.to_string(),
                            param_idx,
                            fn_param_types,
                        ));
                    }
                }
                if let Some((_, ret_tp)) = ret_tparam {
                    if param_is_class_of(param, source, ret_tp) {
                        extra
                            .class_arg_returning_fns
                            .push((qname.to_string(), param_idx));
                    }
                }
                param_idx += 1;
            }
        }
    }
}

fn has_private_modifier(func: Node, source: &str) -> bool {
    let mut cursor = func.walk();
    for child in func.named_children(&mut cursor) {
        if child.kind() == "modifiers" {
            let mut mc = child.walk();
            for m in child.named_children(&mut mc) {
                if m.kind() == "visibility_modifier" && get_node_text(m, source).trim() == "private"
                {
                    return true;
                }
            }
        }
    }
    false
}

fn expression_body_callee(func: Node, source: &str) -> Option<String> {
    let mut cursor = func.walk();
    for child in func.named_children(&mut cursor) {
        if child.kind() == "function_body" {
            let text = get_node_text(child, source);
            if text.trim_start().starts_with('{') {
                return None;
            }
            let expr = child.named_child(0)?;
            if expr.kind() == "call_expression" {
                return simple_callee_shape(expr, source);
            }
        }
    }
    None
}

fn extract_type_parameters(func: Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = func.walk();
    for child in func.named_children(&mut cursor) {
        if child.kind() == "type_parameters" {
            let mut tc = child.walk();
            for tp in child.named_children(&mut tc) {
                if tp.kind() == "type_parameter" {
                    let mut inner = tp.walk();
                    for part in tp.named_children(&mut inner) {
                        if part.kind() == "identifier" {
                            let name = get_node_text(part, source);
                            if !name.is_empty() {
                                out.push(name);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn extract_function_type_param_types(param: Node, source: &str) -> Option<Vec<Option<String>>> {
    let mut cursor = param.walk();
    for child in param.named_children(&mut cursor) {
        if let Some(ft) = find_function_type(child) {
            // Skip receiver function types (`Other.() -> Unit`): `receiver_type`
            // binds `this`, not positional lambda parameters.
            let mut fc = ft.walk();
            if ft
                .named_children(&mut fc)
                .any(|c| c.kind() == "receiver_type")
            {
                return None;
            }
            let mut fc2 = ft.walk();
            for part in ft.named_children(&mut fc2) {
                if part.kind() == "function_type_parameters" {
                    let mut out = Vec::new();
                    let mut pc = part.walk();
                    for p in part.named_children(&mut pc) {
                        // A parameter inside `(File)` or `(f: File)` may be `user_type`,
                        // `nullable_type`, or `parameter` wrapping a type.
                        let ty_text = if p.kind() == "parameter" {
                            p.named_child(1)
                                .map(|t| get_node_text(t, source))
                                .unwrap_or_default()
                        } else {
                            get_node_text(p, source)
                        };
                        out.push(clean_simple_type(&ty_text));
                    }
                    return Some(out);
                }
            }
        }
    }
    None
}

fn find_function_type(node: Node) -> Option<Node> {
    match node.kind() {
        "function_type" => Some(node),
        "nullable_type" | "parenthesized_type" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(found) = find_function_type(child) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn param_is_class_of(param: Node, source: &str, type_param: &str) -> bool {
    let mut cursor = param.walk();
    for child in param.named_children(&mut cursor) {
        if child.kind() == "identifier" {
            continue;
        }
        let text = get_node_text(child, source);
        let trimmed = text.trim().trim_end_matches('?').trim();
        for prefix in [
            "Class<",
            "KClass<",
            "java.lang.Class<",
            "kotlin.reflect.KClass<",
        ] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                if let Some(inner) = rest.strip_suffix('>') {
                    if inner.trim() == type_param {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn clean_simple_type(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('?').trim();
    let base = trimmed.split('<').next()?.trim();
    let leaf = base.rsplit('.').next()?.trim();
    is_plain_ident(leaf).then(|| leaf.to_string())
}

fn is_plain_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn simple_callee_shape(call: Node, source: &str) -> Option<String> {
    let callee = call.named_child(0)?;
    match callee.kind() {
        "identifier" => {
            let t = get_node_text(callee, source);
            is_plain_ident(&t).then_some(t)
        }
        "navigation_expression" => {
            let text = get_node_text(callee, source);
            let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            let parts: Vec<&str> = compact.split('.').collect();
            (parts.len() == 2 && parts.iter().all(|p| is_plain_ident(p))).then_some(compact)
        }
        _ => None,
    }
}

/// Computes an initializer hint for a Kotlin local binding when the generic
/// local-binding pass cannot express it:
/// - `kt_lambda_param:<callee>:<arg_idx>:<param_idx>` (`kg.Z2`)
/// - `if_expression` branch factory shape (`kg.Z3`)
/// - `kt_type_arg:<callee>:<Arg0>,<Arg1>` (`kg.Z5`)
/// - `kt_class_arg:<callee>:<arg_idx>:<Class>` (`kg.Z6`)
pub(crate) fn local_initializer_hint(scope: Node, source: &str, name: &str) -> Option<String> {
    // 1. Lambda parameter (`kg.Z2`).
    if scope.kind() == "lambda_literal" {
        if let Some(hint) = lambda_param_hint(scope, source, name) {
            return Some(hint);
        }
    }

    // 2. Local `property_declaration` (`val x = ...`) inside `scope`.
    let mut found: Option<String> = None;
    let mut count = 0usize;
    let mut stack = vec![scope];
    while let Some(node) = stack.pop() {
        if node.id() != scope.id()
            && matches!(
                node.kind(),
                "function_declaration"
                    | "class_declaration"
                    | "object_declaration"
                    | "lambda_literal"
            )
        {
            continue;
        }
        if node.kind() == "property_declaration" {
            if property_declares_name(node, source, name) {
                count += 1;
                if count > 1 {
                    return None;
                }
                found = property_rhs_hint(node, source);
            }
            continue;
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            stack.push(child);
        }
    }
    found
}

fn lambda_param_hint(lambda: Node, source: &str, name: &str) -> Option<String> {
    let mut param_idx: Option<usize> = None;
    let mut has_explicit_params = false;
    let mut cursor = lambda.walk();
    for child in lambda.named_children(&mut cursor) {
        if child.kind() == "lambda_parameters" {
            has_explicit_params = true;
            let mut pc = child.walk();
            for (idx, p) in child.named_children(&mut pc).enumerate() {
                let ptext = get_node_text(p, source);
                let pname = ptext.split(':').next().unwrap_or("").trim();
                if pname == name {
                    param_idx = Some(idx);
                    break;
                }
            }
        }
    }
    if !has_explicit_params && name == "it" {
        param_idx = Some(0);
    }
    let pidx = param_idx?;

    // Find enclosing `call_expression`:
    // Trailing lambda: call_expression -> [callee, annotated_lambda -> lambda_literal]
    // Or `call_expression -> [callee, call_suffix -> annotated_lambda -> lambda_literal]`
    // Or argument lambda: call_expression -> [..., value_arguments -> value_argument -> lambda_literal]
    let mut cur = lambda.parent()?;
    if cur.kind() == "annotated_lambda" {
        cur = cur.parent()?;
    }
    if cur.kind() == "call_suffix" {
        cur = cur.parent()?;
    }
    if cur.kind() == "call_expression" {
        let callee = simple_callee_shape(cur, source)?;
        // Count preceding value arguments (if any) to get `arg_idx`.
        let mut arg_idx = 0usize;
        let mut cc = cur.walk();
        for child in cur.named_children(&mut cc) {
            if child.kind() == "value_arguments" {
                let mut ac = child.walk();
                arg_idx += child
                    .named_children(&mut ac)
                    .filter(|a| a.kind() == "value_argument")
                    .count();
            }
        }
        return Some(format!("kt_lambda_param:{callee}:{arg_idx}:{pidx}"));
    }
    if cur.kind() == "value_argument" {
        let vargs = cur.parent().filter(|p| p.kind() == "value_arguments")?;
        let mut arg_idx = 0usize;
        let mut ac = vargs.walk();
        for a in vargs.named_children(&mut ac) {
            if a.id() == cur.id() {
                break;
            }
            if a.kind() == "value_argument" {
                arg_idx += 1;
            }
        }
        let mut call = vargs.parent()?;
        if call.kind() == "call_suffix" {
            call = call.parent()?;
        }
        if call.kind() == "call_expression" {
            let callee = simple_callee_shape(call, source)?;
            return Some(format!("kt_lambda_param:{callee}:{arg_idx}:{pidx}"));
        }
    }
    None
}

fn property_declares_name(prop: Node, source: &str, name: &str) -> bool {
    let mut cursor = prop.walk();
    for child in prop.named_children(&mut cursor) {
        if child.kind() == "variable_declaration" {
            let mut vc = child.walk();
            for part in child.named_children(&mut vc) {
                if part.kind() == "identifier" && get_node_text(part, source) == name {
                    return true;
                }
            }
        }
    }
    false
}

fn property_rhs_hint(prop: Node, source: &str) -> Option<String> {
    // Find the RHS expression after `=` in `property_declaration`.
    let mut saw_eq = false;
    let mut rhs: Option<Node> = None;
    let mut cursor = prop.walk();
    for child in prop.children(&mut cursor) {
        if !saw_eq {
            if child.kind() == "=" {
                saw_eq = true;
            }
        } else if child.is_named() {
            rhs = Some(child);
            break;
        }
    }
    let rhs = rhs?;
    let rhs_text = get_node_text(rhs, source);

    // 1. Explicit type arguments: `zqMock<ZqRepo>()` (`kg.Z5`).
    if let Some(hint) = parse_explicit_type_arg_call(&rhs_text) {
        return Some(hint);
    }

    // 2. Class-reference argument: `zqEntry(ZqRepo::class.java)` (`kg.Z6`).
    if rhs.kind() == "call_expression" {
        if let Some(callee) = simple_callee_shape(rhs, source) {
            if let Some((arg_idx, cls)) = find_class_ref_arg(rhs, source) {
                return Some(format!("kt_class_arg:{callee}:{arg_idx}:{cls}"));
            }
        }
    }

    // 3. `if (cond) a() else emptyList()` (`kg.Z3`).
    if rhs.kind() == "if_expression" {
        return if_expression_branch_callee(rhs, source);
    }

    None
}

/// Parses `<callee><Arg0, Arg1>(...)` where `<callee>` is a plain ident or
/// `A.b` and each type argument is a plain identifier.
fn parse_explicit_type_arg_call(raw: &str) -> Option<String> {
    let s = raw.trim();
    let lt = s.find('<')?;
    let gt = s[lt + 1..].find('>')? + lt + 1;
    let callee = s[..lt].trim();
    let after_gt = s[gt + 1..].trim();
    if !after_gt.starts_with('(') || !after_gt.ends_with(')') {
        return None;
    }
    // Callee must be plain ident or `A.b`.
    let callee_parts: Vec<&str> = callee.split('.').collect();
    if callee_parts.is_empty()
        || callee_parts.len() > 2
        || !callee_parts.iter().all(|p| is_plain_ident(p))
    {
        return None;
    }
    let args_raw = &s[lt + 1..gt];
    let mut args = Vec::new();
    for part in args_raw.split(',') {
        let p = part.trim();
        if !is_plain_ident(p) {
            return None;
        }
        args.push(p);
    }
    if args.is_empty() {
        return None;
    }
    Some(format!("kt_type_arg:{callee}:{}", args.join(",")))
}

fn find_class_ref_arg(call: Node, source: &str) -> Option<(usize, String)> {
    let mut cursor = call.walk();
    for child in call.named_children(&mut cursor) {
        let vargs = if child.kind() == "value_arguments" {
            Some(child)
        } else if child.kind() == "call_suffix" {
            let mut sc = child.walk();
            let found = child
                .named_children(&mut sc)
                .find(|c| c.kind() == "value_arguments");
            found
        } else {
            None
        };
        if let Some(vargs) = vargs {
            let mut ac = vargs.walk();
            let mut idx = 0usize;
            for arg in vargs.named_children(&mut ac) {
                if arg.kind() != "value_argument" {
                    continue;
                }
                let text = get_node_text(arg, source);
                let trimmed = text.trim();
                let cls = trimmed
                    .strip_suffix("::class.java")
                    .or_else(|| trimmed.strip_suffix("::class"))
                    .map(str::trim);
                if let Some(cls) = cls {
                    if is_plain_ident(cls) {
                        return Some((idx, cls.to_string()));
                    }
                }
                idx += 1;
            }
        }
    }
    None
}

fn if_expression_branch_callee(if_expr: Node, source: &str) -> Option<String> {
    let mut bodies = Vec::new();
    let mut cursor = if_expr.walk();
    for child in if_expr.named_children(&mut cursor) {
        if child.kind() == "control_structure_body" {
            bodies.push(child);
        }
    }
    if bodies.len() != 2 {
        return None;
    }
    let a = branch_expr_callee(bodies[0], source);
    let b = branch_expr_callee(bodies[1], source);
    match (a.as_deref(), b.as_deref()) {
        (Some(x), Some(y)) if x == y => Some(x.to_string()),
        (Some(x), Some(y)) if is_kotlin_empty_fallback(y) && !is_kotlin_empty_fallback(x) => {
            Some(x.to_string())
        }
        (Some(x), Some(y)) if is_kotlin_empty_fallback(x) && !is_kotlin_empty_fallback(y) => {
            Some(y.to_string())
        }
        _ => None,
    }
}

fn branch_expr_callee(body: Node, source: &str) -> Option<String> {
    let inner = body.named_child(0)?;
    match inner.kind() {
        "call_expression" => simple_callee_shape(inner, source),
        "null_literal" => Some("null".to_string()),
        _ => None,
    }
}

fn is_kotlin_empty_fallback(name: &str) -> bool {
    matches!(
        name,
        "emptyList"
            | "emptySet"
            | "emptyMap"
            | "listOf"
            | "setOf"
            | "mapOf"
            | "mutableListOf"
            | "mutableSetOf"
            | "mutableMapOf"
            | "arrayListOf"
            | "hashSetOf"
            | "hashMapOf"
            | "null"
    )
}
