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

use super::{file_import, first_string_literal};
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
            // `require __DIR__ . '/util.php'` and `require dirname(__FILE__) . '/util.php'`
            // name a path relative to the importing file's directory. Normalise
            // the concatenated tail to a `./`- or `../`-prefixed relative
            // specifier so `importpath::normalize_rel` resolves it against the
            // importing directory instead of rejecting the leading slash.
            let Some(specifier) = first_string_literal(node, source) else {
                return;
            };
            let specifier = if is_dir_concat(node, source) {
                let Some(normalized) = normalize_dir_relative(&specifier) else {
                    return;
                };
                normalized
            } else {
                specifier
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

/// Whether `require`/`include` concatenates `__DIR__` or `dirname(__FILE__)`
/// onto a path literal (optionally wrapped in parentheses).
fn is_dir_concat(node: Node, source: &str) -> bool {
    let Some(mut expr) = node.named_child(0) else {
        return false;
    };
    while expr.kind() == "parenthesized_expression" {
        let Some(inner) = expr.named_child(0) else {
            return false;
        };
        expr = inner;
    }
    if expr.kind() != "binary_expression" {
        return false;
    }
    let Some(operator) = expr.child_by_field_name("operator") else {
        return false;
    };
    if get_node_text(operator, source).trim() != "." {
        return false;
    }
    let Some(left) = expr.child_by_field_name("left") else {
        return false;
    };
    is_dir_base(left, source)
}

fn is_dir_base(node: Node, source: &str) -> bool {
    let text = get_node_text(node, source);
    if text.trim().eq_ignore_ascii_case("__DIR__") {
        return true;
    }
    if node.kind() != "function_call_expression" {
        return false;
    }
    let Some(function) = node.child_by_field_name("function") else {
        return false;
    };
    let func_name = get_node_text(function, source);
    if !func_name
        .trim()
        .trim_start_matches('\\')
        .eq_ignore_ascii_case("dirname")
    {
        return false;
    }
    let Some(arguments) = node.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = arguments.walk();
    let args: Vec<Node> = arguments.named_children(&mut cursor).collect();
    args.len() == 1
        && get_node_text(args[0], source)
            .trim()
            .eq_ignore_ascii_case("__FILE__")
}

fn normalize_dir_relative(specifier: &str) -> Option<String> {
    let trimmed = specifier.trim_start_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("./") || trimmed.starts_with("../") {
        Some(trimmed.to_string())
    } else {
        Some(format!("./{trimmed}"))
    }
}

/// `use A\B\C;`, `use A\B\{C, D as AliasD};` and `use function A\B\c;` all reach here.
///
/// Each `namespace_use_clause` names one target, so a grouped declaration emits
/// one import per clause rather than one for the group — the group is sugar,
/// and collapsing it would under-report the file's actual dependencies.
fn extract_namespace_use(node: Node, source: &str, imports: &mut Vec<ExtractedImport>) {
    let raw = get_node_text(node, source);
    let group_prefix = node
        .named_children(&mut node.walk())
        .find(|child| child.kind() == "namespace_name")
        .map(|prefix| {
            get_node_text(prefix, source)
                .trim()
                .trim_matches('\\')
                .to_string()
        })
        .filter(|prefix| !prefix.is_empty());

    let mut cursor = node.walk();
    let mut emitted = false;
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "namespace_use_clause" => {
                emitted |= push_qualified_names(child, None, source, &raw, node, imports);
            }
            "namespace_use_group" => {
                let mut group_cursor = child.walk();
                for clause in child.named_children(&mut group_cursor) {
                    if clause.kind() != "namespace_use_clause" {
                        continue;
                    }
                    emitted |= push_qualified_names(
                        clause,
                        group_prefix.as_deref(),
                        source,
                        &raw,
                        node,
                        imports,
                    );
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
        push_qualified_names(node, None, source, &raw, node, imports);
    }
}

fn push_qualified_names(
    scope: Node,
    prefix: Option<&str>,
    source: &str,
    raw: &str,
    span_node: Node,
    imports: &mut Vec<ExtractedImport>,
) -> bool {
    let alias_node = scope.child_by_field_name("alias");
    let alias = alias_node
        .map(|node| get_node_text(node, source).trim().to_string())
        .filter(|text| !text.is_empty());
    let alias_id = alias_node.map(|node| node.id());

    let mut cursor = scope.walk();
    let mut emitted = false;
    for child in scope.named_children(&mut cursor) {
        if Some(child.id()) == alias_id {
            continue;
        }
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
        let mut import = file_import(raw, specifier, node_span(span_node));
        import.alias = alias.clone();
        imports.push(import);
        emitted = true;
    }
    emitted
}
