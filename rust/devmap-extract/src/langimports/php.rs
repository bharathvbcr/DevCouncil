//! PHP `use`, `require`, `include`, and `namespace` scope extraction.
//!
//! Two syntaxes with different standing, both emitted and both documented as
//! what they are:
//!
//! * `require 'lib/util.php'` and `require __DIR__ . '/util.php'` name a file
//!   outright. `__DIR__` and `dirname(__FILE__)` concatenations are normalized
//!   to `./`-prefixed relative specifiers so the resolver's `normalize_rel`
//!   resolves them against the importing file's directory without relaxing
//!   leading-slash rejection.
//! * `use App\Foo\Bar;`, `use App\Foo\Bar as Alias;`, and grouped
//!   `use A\B\{C, D as AliasD};` name symbols in PHP namespaces. They are
//!   resolved first against the corpus-wide `PhpNamespaceIndex`, falling back
//!   to Composer PSR-4 mappings and static PHP roots only when the namespace
//!   index has no match.

use tree_sitter::Node;

use super::{file_import, first_string_literal, unquote};
use crate::model::{
    ExtractedImport, PhpNamespaceScope, PhpUseFact, PhpUseKind, TextRange,
    MAX_PHP_NAMESPACE_SCOPES_PER_FILE, MAX_PHP_USES_PER_FILE,
};
use crate::treesitter::{get_node_text, node_span};

#[derive(Debug, Default)]
pub(crate) struct PhpUsingExtraction {
    pub(crate) usings: Vec<PhpUseFact>,
    pub(crate) namespace_scopes: Vec<PhpNamespaceScope>,
    pub(crate) capped: bool,
    pub(crate) diagnostics: Vec<String>,
}

/// Normalize a PHP namespace or FQN: strip whitespace and leading/trailing `\`.
pub(crate) fn normalize_php_fqn(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if ch == '\\' {
            if !out.is_empty() && !prev_sep {
                out.push('\\');
                prev_sep = true;
            }
        } else {
            out.push(ch);
            prev_sep = false;
        }
    }
    if out.ends_with('\\') {
        out.pop();
    }
    out
}

pub(crate) fn extract_use_and_require(
    node: Node,
    source: &str,
    imports: &mut Vec<ExtractedImport>,
) {
    match node.kind() {
        "namespace_use_declaration" => extract_namespace_use(node, source, imports),
        "require_expression"
        | "require_once_expression"
        | "include_expression"
        | "include_once_expression" => {
            let Some(specifier) = extract_require_specifier(node, source) else {
                return;
            };
            imports.push(file_import(
                &get_node_text(node, source),
                specifier,
                node_span(node),
            ));
        }
        _ => {}
    }
}

fn unwrap_parens(mut node: Node) -> Node {
    for _ in 0..4 {
        if node.kind() == "parenthesized_expression" {
            if let Some(inner) = node.named_child(0) {
                node = inner;
                continue;
            }
        }
        break;
    }
    node
}

fn plain_string_literal(node: Node, source: &str) -> Option<String> {
    let node = unwrap_parens(node);
    match node.kind() {
        "string" => {
            let text = unquote(&get_node_text(node, source));
            (!text.is_empty()).then_some(text)
        }
        "encapsed_string" => {
            // Only accept a double-quoted string with no interpolated variables.
            let mut cursor = node.walk();
            let has_interp = node
                .named_children(&mut cursor)
                .any(|c| c.kind() != "string_content" && c.kind() != "escape_sequence");
            if has_interp {
                return None;
            }
            let text = unquote(&get_node_text(node, source));
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// Recognize `__DIR__`, `dirname(__FILE__)`, or `dirname(__DIR__)` on the left
/// side of a PHP string concatenation. Returns the relative prefix (`"./"` or
/// `"../"`).
fn dir_base_prefix(node: Node, source: &str) -> Option<&'static str> {
    let node = unwrap_parens(node);
    let text = get_node_text(node, source);
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if compact == "__DIR__" {
        return Some("./");
    }
    if node.kind() == "function_call_expression" {
        let func = node
            .child_by_field_name("function")
            .map(|f| get_node_text(f, source).trim().to_ascii_lowercase())
            .unwrap_or_default();
        let func_bare = func.trim_start_matches('\\');
        if func_bare == "dirname" {
            let args = node.child_by_field_name("arguments")?;
            let mut cursor = args.walk();
            let arg_nodes: Vec<Node> = args
                .named_children(&mut cursor)
                .filter(|c| c.kind() == "argument")
                .collect();
            if arg_nodes.len() == 1 {
                let arg_text: String = get_node_text(arg_nodes[0], source)
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                if arg_text == "__FILE__" {
                    return Some("./");
                }
                if arg_text == "__DIR__" {
                    return Some("../");
                }
            }
        }
    }
    None
}

fn extract_require_specifier(node: Node, source: &str) -> Option<String> {
    let expr = node.named_child(0)?;
    let expr = unwrap_parens(expr);
    if expr.kind() == "binary_expression" {
        let op = expr
            .child_by_field_name("operator")
            .map(|n| get_node_text(n, source))
            .unwrap_or_default();
        if op.trim() == "." {
            if let (Some(left), Some(right)) = (
                expr.child_by_field_name("left"),
                expr.child_by_field_name("right"),
            ) {
                if let Some(prefix) = dir_base_prefix(left, source) {
                    let rhs = plain_string_literal(right, source)?;
                    let tail = rhs.trim_start_matches(['/', '\\']);
                    if tail.is_empty() {
                        return None;
                    }
                    return Some(format!("{prefix}{tail}"));
                }
            }
        }
    }
    if let Some(literal) = plain_string_literal(expr, source) {
        return Some(literal);
    }
    first_string_literal(node, source)
}

fn clause_use_kind(node: Node, source: &str, default_kind: PhpUseKind) -> PhpUseKind {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.is_named() {
            continue;
        }
        let text = get_node_text(child, source).trim().to_ascii_lowercase();
        match text.as_str() {
            "function" => return PhpUseKind::Function,
            "const" => return PhpUseKind::Const,
            _ => {}
        }
    }
    default_kind
}

fn extract_clause_target_and_alias(clause: Node, source: &str) -> Option<(String, Option<String>)> {
    let mut target: Option<String> = None;
    let mut alias: Option<String> = None;

    if let Some(alias_node) = clause.child_by_field_name("alias") {
        let text = get_node_text(alias_node, source).trim().to_string();
        if !text.is_empty() {
            alias = Some(text);
        }
    }

    let mut cursor = clause.walk();
    for child in clause.named_children(&mut cursor) {
        match child.kind() {
            "namespace_aliasing_clause" => {
                let mut ac = child.walk();
                let name_node = child.named_children(&mut ac).find(|n| n.kind() == "name");
                if let Some(name_node) = name_node {
                    let text = get_node_text(name_node, source).trim().to_string();
                    if !text.is_empty() {
                        alias = Some(text);
                    }
                }
            }
            "qualified_name" | "namespace_name" | "name" => {
                if target.is_none() {
                    let norm = normalize_php_fqn(&get_node_text(child, source));
                    if !norm.is_empty() {
                        target = Some(norm);
                    }
                } else if alias.is_none() {
                    // Fallback if a grammar puts the alias `name` directly as
                    // a second name child without `namespace_aliasing_clause`.
                    let text = get_node_text(child, source).trim().to_string();
                    if !text.is_empty() {
                        alias = Some(text);
                    }
                }
            }
            _ => {}
        }
    }

    target.map(|t| (t, alias))
}

fn parse_namespace_use_declaration(
    node: Node,
    source: &str,
) -> Vec<(PhpUseKind, String, Option<String>)> {
    let decl_kind = clause_use_kind(node, source, PhpUseKind::Class);
    let mut out = Vec::new();

    // Check for grouped `use Prefix\{A, B as AliasB};`.
    let mut group_node: Option<Node> = None;
    let mut group_prefix: Option<String> = None;
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "namespace_use_group" => {
                group_node = Some(child);
            }
            "namespace_name" | "qualified_name" | "name" => {
                let norm = normalize_php_fqn(&get_node_text(child, source));
                if !norm.is_empty() {
                    group_prefix = Some(norm);
                }
            }
            _ => {}
        }
    }

    if let Some(group) = group_node {
        let mut gcursor = group.walk();
        for clause in group.named_children(&mut gcursor) {
            if !matches!(
                clause.kind(),
                "namespace_use_clause" | "namespace_use_group_clause"
            ) {
                continue;
            }
            let kind = clause_use_kind(clause, source, decl_kind);
            if let Some((suffix, alias)) = extract_clause_target_and_alias(clause, source) {
                let full = match &group_prefix {
                    Some(prefix) if !prefix.is_empty() => format!("{prefix}\\{suffix}"),
                    _ => suffix,
                };
                out.push((kind, normalize_php_fqn(&full), alias));
            }
        }
        return out;
    }

    // Standard `use A\B\C;`, `use A\B\C as Alias;`, `use A\B\C, A\B\D;`.
    let mut ccursor = node.walk();
    for clause in node.named_children(&mut ccursor) {
        if clause.kind() != "namespace_use_clause" {
            continue;
        }
        let kind = clause_use_kind(clause, source, decl_kind);
        if let Some((target, alias)) = extract_clause_target_and_alias(clause, source) {
            out.push((kind, target, alias));
        }
    }

    if out.is_empty() {
        // Grammar fallback: flattened declaration with name directly under node.
        if let Some(prefix) = group_prefix {
            out.push((decl_kind, prefix, None));
        }
    }

    out
}

/// `use A\B\C;`, `use A\B\{C, D as AliasD};` and `use function A\B\c;` all
/// reach here.
///
/// Each clause names one target, so a grouped declaration emits one import per
/// clause with the group prefix joined and any `as` alias recorded.
fn extract_namespace_use(node: Node, source: &str, imports: &mut Vec<ExtractedImport>) {
    let raw = get_node_text(node, source);
    let span = node_span(node);
    for (_kind, target, explicit_alias) in parse_namespace_use_declaration(node, source) {
        if target.is_empty() {
            continue;
        }
        let bare = target.rsplit('\\').next().unwrap_or(&target).to_string();
        let local = explicit_alias.clone().unwrap_or_else(|| bare.clone());
        imports.push(ExtractedImport {
            raw_import: raw.clone(),
            module_specifier: target,
            imported_names: vec![bare],
            local_names: vec![local],
            alias: explicit_alias,
            span: span.clone(),
            path_load: None,
        });
    }
}

/// Collect all PHP `namespace_definition` scopes (both statement and bracketed
/// forms) and `namespace_use_declaration` facts from a parsed PHP syntax tree.
pub(crate) fn collect_php_uses_and_namespaces(root: Node, source: &str) -> PhpUsingExtraction {
    let mut out = PhpUsingExtraction::default();

    struct RawScope {
        start_byte: usize,
        end_byte: usize,
        is_bracketed: bool,
        path: String,
    }

    let mut raw_scopes: Vec<RawScope> = Vec::new();
    let mut raw_use_nodes: Vec<Node> = Vec::new();

    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        match node.kind() {
            "namespace_definition" => {
                let name_node = node.child_by_field_name("name").or_else(|| {
                    let mut nc = node.walk();
                    let found = node
                        .named_children(&mut nc)
                        .find(|c| matches!(c.kind(), "namespace_name" | "name"));
                    found
                });
                let path = name_node
                    .map(|n| normalize_php_fqn(&get_node_text(n, source)))
                    .unwrap_or_default();
                let body_node = node.child_by_field_name("body").or_else(|| {
                    let mut bc = node.walk();
                    let found = node
                        .named_children(&mut bc)
                        .find(|c| c.kind() == "compound_statement");
                    found
                });
                if let Some(body) = body_node {
                    raw_scopes.push(RawScope {
                        start_byte: body.start_byte(),
                        end_byte: body.end_byte(),
                        is_bracketed: true,
                        path,
                    });
                } else {
                    raw_scopes.push(RawScope {
                        start_byte: node.start_byte(),
                        end_byte: root.end_byte(),
                        is_bracketed: false,
                        path,
                    });
                }
            }
            "namespace_use_declaration" => {
                raw_use_nodes.push(node);
            }
            _ => {}
        }

        let mut children: Vec<Node> = node.named_children(&mut cursor).collect();
        children.reverse();
        stack.extend(children);
    }

    raw_scopes.sort_by_key(|s| (s.start_byte, s.end_byte));
    // Statement-form namespaces (`namespace A; ... namespace B; ...`) extend
    // until the next namespace_definition starts (or EOF).
    for i in 0..raw_scopes.len() {
        if !raw_scopes[i].is_bracketed {
            if let Some(next) = raw_scopes.get(i + 1) {
                if next.start_byte > raw_scopes[i].start_byte
                    && next.start_byte < raw_scopes[i].end_byte
                {
                    raw_scopes[i].end_byte = next.start_byte;
                }
            }
        }
    }

    for scope in raw_scopes {
        if out.namespace_scopes.len() < MAX_PHP_NAMESPACE_SCOPES_PER_FILE {
            out.namespace_scopes.push(PhpNamespaceScope {
                span: TextRange {
                    start_byte: scope.start_byte,
                    end_byte: scope.end_byte,
                },
                path: scope.path,
            });
        } else if !out.capped {
            out.capped = true;
            out.diagnostics.push(format!(
                "PHP namespace scope cap ({MAX_PHP_NAMESPACE_SCOPES_PER_FILE}) reached"
            ));
        }
    }

    let file_span = TextRange {
        start_byte: 0,
        end_byte: root.end_byte(),
    };

    for use_node in raw_use_nodes {
        let byte = use_node.start_byte();
        let scope_span = out
            .namespace_scopes
            .iter()
            .filter(|s| s.span.start_byte <= byte && byte <= s.span.end_byte)
            .min_by_key(|s| s.span.end_byte - s.span.start_byte)
            .map(|s| s.span.clone())
            .unwrap_or_else(|| file_span.clone());

        for (kind, target, explicit_alias) in parse_namespace_use_declaration(use_node, source) {
            if target.is_empty() {
                continue;
            }
            let alias = explicit_alias
                .unwrap_or_else(|| target.rsplit('\\').next().unwrap_or(&target).to_string());
            if out.usings.len() < MAX_PHP_USES_PER_FILE {
                out.usings.push(PhpUseFact {
                    kind,
                    scope_span: scope_span.clone(),
                    target,
                    alias,
                });
            } else if !out.capped {
                out.capped = true;
                out.diagnostics.push(format!(
                    "PHP use directive cap ({MAX_PHP_USES_PER_FILE}) reached"
                ));
            }
        }
    }

    out.usings.sort();
    out.usings.dedup();
    out.namespace_scopes.sort();
    out.namespace_scopes.dedup();
    out
}
