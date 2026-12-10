//! Function and module calls in Terraform / OpenTofu (HCL).
//!
//! HCL has two call-shaped constructs in `tree-sitter-hcl`:
//!
//! 1. `function_call` expressions (`lower(var.name)`, `format("%s", ...)`,
//!    `merge(var.tags, local.extra)`), attributed to the nearest enclosing
//!    addressable Terraform `block` (or file scope when inside an unlabelled
//!    block such as `locals`).
//! 2. `module "<label>" { ... }` blocks, which invoke a Terraform child module
//!    and are recorded at file scope with `receiver_expr: Some("module")`.

use tree_sitter::Node;

use crate::model::{ExtractedCall, ExtractedReference, ReferenceKind};
use crate::treesitter::{get_node_text, hcl_block_address, node_span};

/// Record the HCL function or module call performed by `node`, if any.
pub fn extract_hcl_call(
    node: Node,
    source: &str,
    file_symbol_name: &str,
    calls: &mut Vec<ExtractedCall>,
    references: &mut Vec<ExtractedReference>,
) {
    match node.kind() {
        "function_call" => extract_function_call(node, source, file_symbol_name, calls, references),
        "block" => extract_module_call(node, source, file_symbol_name, calls, references),
        _ => {}
    }
}

fn extract_function_call(
    node: Node,
    source: &str,
    file_symbol_name: &str,
    calls: &mut Vec<ExtractedCall>,
    references: &mut Vec<ExtractedReference>,
) {
    let mut cursor = node.walk();
    let Some(name_node) = node
        .named_children(&mut cursor)
        .find(|child| child.kind() == "identifier")
    else {
        return;
    };
    let callee_name = get_node_text(name_node, source);
    if callee_name.is_empty() {
        return;
    }

    let caller_symbol = Some(enclosing_hcl_caller(node, source, file_symbol_name));
    references.push(ExtractedReference {
        name: callee_name.clone(),
        kind: ReferenceKind::Call,
        span: node_span(name_node),
        enclosing_symbol: caller_symbol.clone(),
        assigned_to: None,
        receiver_expr: None,
    });
    calls.push(ExtractedCall {
        caller_symbol,
        callee_name,
        receiver_expr: None,
        span: node_span(node),
    });
}

fn extract_module_call(
    node: Node,
    source: &str,
    file_symbol_name: &str,
    calls: &mut Vec<ExtractedCall>,
    references: &mut Vec<ExtractedReference>,
) {
    let Some(block_type) = node.named_child(0) else {
        return;
    };
    if block_type.kind() != "identifier" || get_node_text(block_type, source).trim() != "module" {
        return;
    }
    let Some(label_node) = node.named_child(1) else {
        return;
    };
    if label_node.kind() != "string_lit" {
        return;
    }
    let label = get_node_text(label_node, source)
        .trim()
        .trim_matches('"')
        .to_string();
    if label.is_empty() {
        return;
    }

    let caller_symbol = Some(file_symbol_name.to_string());
    references.push(ExtractedReference {
        name: label.clone(),
        kind: ReferenceKind::Call,
        span: node_span(label_node),
        enclosing_symbol: caller_symbol.clone(),
        assigned_to: None,
        receiver_expr: None,
    });
    calls.push(ExtractedCall {
        caller_symbol,
        callee_name: label,
        receiver_expr: Some("module".to_string()),
        span: node_span(node),
    });
}

fn enclosing_hcl_caller(node: Node, source: &str, file_symbol_name: &str) -> String {
    let mut parent = node.parent();
    while let Some(current) = parent {
        if current.kind() == "block" {
            if let Some(address) = hcl_block_address(current, source) {
                return format!("{file_symbol_name}::{address}");
            }
        }
        parent = current.parent();
    }
    file_symbol_name.to_string()
}
