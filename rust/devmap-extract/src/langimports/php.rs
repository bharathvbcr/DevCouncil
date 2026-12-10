//! PHP `use`, `require` and `include`.
//!
//! Two syntaxes with different standing, both emitted and both documented as
//! what they are:
//!
//! * `require 'lib/util.php'` names a file outright. It is the same claim
//!   `#include` makes and belongs here without qualification.
//! * `use App\Foo\Bar;` names a class in a namespace. PSR-4 maps that to
//!   `src/Foo/Bar.php`, and PSR-4 is a *convention* enforced by Composer's
//!   autoloader rather than a rule of the language — a weaker footing than
//!   Java's, and it is stated rather than glossed. It is still emitted, because
//!   the failure mode is bounded in the safe direction: a specifier that maps
//!   to no indexed file produces no edge at all, so a project that does not
//!   follow PSR-4 loses nothing it had, and one that does gains a real edge.

use tree_sitter::Node;

use super::{aliased_import, file_import, unquote};
use crate::model::ExtractedImport;
use crate::treesitter::{get_node_text, node_span};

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
            let Some(arg) = node.named_child(0) else {
                return;
            };
            let Some(specifier) = extract_require_specifier(arg, source) else {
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

/// Extract a static path specifier from a `require`/`include` argument.
///
/// Handles plain string literals (`'lib/util.php'`) as well as `__DIR__` and
/// `dirname(__FILE__)` string concatenations (`__DIR__ . '/util.php'`),
/// normalizing the latter into explicit `./`-prefixed relative specifiers so
/// `normalize_rel` resolves them against the importing directory without
/// weakening its leading-slash rejection for true absolute paths.
///
/// Dynamic expressions (`resolve('util.php')`, `$path`, `$dir . '/util.php'`,
/// interpolated `"$dir/util.php"`) return `None`.
fn extract_require_specifier(node: Node, source: &str) -> Option<String> {
    let expr = unwrap_parens(node);
    if let Some(literal) = static_php_string(expr, source) {
        return (!literal.is_empty()).then_some(literal);
    }
    let suffix = dir_concat_suffix(expr, source)?;
    let trimmed = suffix.trim_start_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("./") || trimmed.starts_with("../") {
        Some(trimmed.to_string())
    } else {
        Some(format!("./{trimmed}"))
    }
}

fn unwrap_parens(mut node: Node) -> Node {
    let mut depth = 0u8;
    while node.kind() == "parenthesized_expression" && depth < 8 {
        let Some(inner) = node.named_child(0) else {
            break;
        };
        node = inner;
        depth += 1;
    }
    node
}

/// Text of a non-interpolated PHP string literal, or `None` for any other node.
fn static_php_string(node: Node, source: &str) -> Option<String> {
    let node = unwrap_parens(node);
    match node.kind() {
        "string" => {
            let text = unquote(&get_node_text(node, source));
            (!text.is_empty()).then_some(text)
        }
        "encapsed_string" => {
            // Double-quoted strings without variable interpolation only contain
            // `string_content` / `escape_sequence` named children.
            let mut cursor = node.walk();
            let has_dynamic = node
                .named_children(&mut cursor)
                .any(|child| !matches!(child.kind(), "string_content" | "escape_sequence"));
            if has_dynamic {
                return None;
            }
            let text = unquote(&get_node_text(node, source));
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// If `node` is a `.` concatenation rooted at `__DIR__` or `dirname(__FILE__)`
/// followed solely by static string literals, return the concatenated suffix.
fn dir_concat_suffix(node: Node, source: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = unwrap_parens(node);
    let mut depth = 0u8;
    while current.kind() == "binary_expression" && depth < 16 {
        let operator = current
            .child_by_field_name("operator")
            .map(|op| get_node_text(op, source));
        if operator.as_deref() != Some(".") {
            return None;
        }
        let left = current.child_by_field_name("left")?;
        let right = current.child_by_field_name("right")?;
        parts.push(static_php_string(right, source)?);
        let left = unwrap_parens(left);
        if is_current_dir_expr(left, source) {
            parts.reverse();
            return Some(parts.concat());
        }
        current = left;
        depth += 1;
    }
    None
}

/// Whether `node` evaluates to the importing file's directory:
/// `__DIR__` or `dirname(__FILE__)`.
fn is_current_dir_expr(node: Node, source: &str) -> bool {
    let node = unwrap_parens(node);
    let text = get_node_text(node, source);
    if text.trim() == "__DIR__" {
        return true;
    }
    if node.kind() == "function_call_expression" {
        let Some(function) = node.child_by_field_name("function") else {
            return false;
        };
        let fn_name = get_node_text(function, source);
        let fn_bare = fn_name.trim().trim_start_matches('\\');
        if !fn_bare.eq_ignore_ascii_case("dirname") {
            return false;
        }
        let Some(args) = node.child_by_field_name("arguments") else {
            return false;
        };
        let mut cursor = args.walk();
        let mut arg_nodes = args.named_children(&mut cursor);
        let Some(first_arg) = arg_nodes.next() else {
            return false;
        };
        // `dirname(__FILE__, 2)` climbs parent directories; only the single-arg
        // form names the importing file's own directory.
        if arg_nodes.next().is_some() {
            return false;
        }
        return get_node_text(first_arg, source).trim() == "__FILE__";
    }
    false
}

/// `use A\B\C;`, `use A\B\{C, D as AliasD};` and `use function A\B\c;` all reach here.
///
/// Each `namespace_use_clause` names one target, so a grouped declaration emits
/// one import per clause rather than one for the group — the group is sugar,
/// and collapsing it would under-report the file's actual dependencies.
fn extract_namespace_use(node: Node, source: &str, imports: &mut Vec<ExtractedImport>) {
    let raw = get_node_text(node, source);
    let mut cursor = node.walk();
    let mut group_prefix: Option<String> = None;
    let mut emitted = false;
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "namespace_name" => {
                let prefix = get_node_text(child, source)
                    .trim()
                    .trim_matches('\\')
                    .to_string();
                if !prefix.is_empty() {
                    group_prefix = Some(prefix);
                }
            }
            "namespace_use_clause" => {
                emitted |= push_use_clause(child, None, source, &raw, node, imports);
            }
            "namespace_use_group" => {
                let mut group_cursor = child.walk();
                for clause in child.named_children(&mut group_cursor) {
                    if clause.kind() == "namespace_use_clause" {
                        emitted |= push_use_clause(
                            clause,
                            group_prefix.as_deref(),
                            source,
                            &raw,
                            node,
                            imports,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    if !emitted {
        // A grammar release that flattens the clause puts the qualified name
        // directly under the declaration. Falling back keeps this arm from
        // silently extracting nothing, which is the failure mode the whole
        // module exists to remove.
        push_qualified_names(node, group_prefix.as_deref(), source, &raw, node, imports);
    }
}

fn push_use_clause(
    clause: Node,
    prefix: Option<&str>,
    source: &str,
    raw: &str,
    span_node: Node,
    imports: &mut Vec<ExtractedImport>,
) -> bool {
    let alias = clause
        .child_by_field_name("alias")
        .map(|node| get_node_text(node, source).trim().to_string())
        .filter(|name| !name.is_empty());

    let mut cursor = clause.walk();
    let target = clause
        .named_children(&mut cursor)
        .find(|child| {
            matches!(child.kind(), "qualified_name" | "namespace_name" | "name")
                && clause.child_by_field_name("alias").map(|a| a.id()) != Some(child.id())
        })
        .map(|child| {
            get_node_text(child, source)
                .trim()
                .trim_start_matches('\\')
                .to_string()
        });

    let Some(target) = target.filter(|t| !t.is_empty()) else {
        return false;
    };
    let specifier = match prefix {
        Some(prefix) if !prefix.is_empty() => format!("{prefix}\\{target}"),
        _ => target,
    };
    let imported_name = specifier
        .rsplit('\\')
        .next()
        .unwrap_or(&specifier)
        .to_string();
    if imported_name.is_empty() {
        return false;
    }
    imports.push(aliased_import(
        raw,
        specifier,
        imported_name,
        alias,
        node_span(span_node),
    ));
    true
}

fn push_qualified_names(
    scope: Node,
    prefix: Option<&str>,
    source: &str,
    raw: &str,
    span_node: Node,
    imports: &mut Vec<ExtractedImport>,
) -> bool {
    let mut cursor = scope.walk();
    let mut emitted = false;
    for child in scope.named_children(&mut cursor) {
        if !matches!(child.kind(), "qualified_name" | "namespace_name" | "name") {
            continue;
        }
        let target = get_node_text(child, source)
            .trim()
            .trim_start_matches('\\')
            .to_string();
        if target.is_empty() {
            continue;
        }
        let specifier = match prefix {
            Some(prefix) if !prefix.is_empty() => format!("{prefix}\\{target}"),
            _ => target,
        };
        let imported_name = specifier
            .rsplit('\\')
            .next()
            .unwrap_or(&specifier)
            .to_string();
        if imported_name.is_empty() {
            continue;
        }
        imports.push(aliased_import(
            raw,
            specifier,
            imported_name,
            None,
            node_span(span_node),
        ));
        emitted = true;
    }
    emitted
}
