//! Function, method, and constructor calls in CFML (tag dialect and `<cfscript>`).
//!
//! `tree-sitter-cfml` ships both `LANGUAGE_CFML` (the tag dialect) and
//! `LANGUAGE_CFSCRIPT` (the script dialect). In `LANGUAGE_CFML`, tag-level
//! expressions such as `<cfset x = helper(1)>` parse directly into
//! `call_expression` / `new_expression` nodes, while `<cfscript>` bodies and
//! script-syntax `.cfc` components appear as opaque `cf_script_content` /
//! `cf_component_content` regions. This module handles both by re-parsing
//! embedded script regions with `LANGUAGE_CFSCRIPT` and projecting their spans
//! back onto the outer source file.

use std::cell::RefCell;

use tree_sitter::{Node, Parser};

use crate::model::{ExtractedCall, ExtractedReference, ReferenceKind, Span};
use crate::treesitter::{node_span, split_call_target};

use super::scope::{enclosing_emitted_symbol, receiver_from};

/// Maximum nodes walked inside a single embedded `<cfscript>` / component
/// region to bound work on adversarial or generated inputs.
const MAX_CFSCRIPT_NODES: usize = 100_000;

thread_local! {
    static CFSCRIPT_PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
}

/// Record the CFML call(s) performed by `node`, if any.
pub fn extract_cfml_call(
    node: Node,
    source: &str,
    file_symbol_name: &str,
    calls: &mut Vec<ExtractedCall>,
    references: &mut Vec<ExtractedReference>,
) {
    match node.kind() {
        "call_expression" | "new_expression" => {
            let caller_symbol = enclosing_emitted_symbol(node, source, "cfml", file_symbol_name);
            emit_call_node(node, source, 0, &caller_symbol, calls, references);
        }
        "cf_script_content" | "cf_component_content" => {
            extract_embedded_cfscript(node, source, file_symbol_name, calls, references);
        }
        _ => {}
    }
}

fn extract_embedded_cfscript(
    outer_node: Node,
    source: &str,
    file_symbol_name: &str,
    calls: &mut Vec<ExtractedCall>,
    references: &mut Vec<ExtractedReference>,
) {
    let start = outer_node.start_byte();
    let end = outer_node.end_byte();
    if start >= end
        || end > source.len()
        || !source.is_char_boundary(start)
        || !source.is_char_boundary(end)
    {
        return;
    }
    let script = &source[start..end];
    if script.trim().is_empty() {
        return;
    }

    let tree = CFSCRIPT_PARSER.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            let mut parser = Parser::new();
            if parser
                .set_language(&tree_sitter_cfml::LANGUAGE_CFSCRIPT.into())
                .is_err()
            {
                return None;
            }
            *guard = Some(parser);
        }
        guard.as_mut().and_then(|parser| parser.parse(script, None))
    });
    let Some(tree) = tree else {
        return;
    };

    let caller_symbol = enclosing_emitted_symbol(outer_node, source, "cfml", file_symbol_name);
    let mut worklist = vec![tree.root_node()];
    let mut visited = 0usize;
    while let Some(node) = worklist.pop() {
        visited += 1;
        if visited > MAX_CFSCRIPT_NODES {
            break;
        }
        if matches!(node.kind(), "call_expression" | "new_expression") {
            emit_call_node(node, script, start, &caller_symbol, calls, references);
        }
        let child_count = node.child_count();
        for idx in (0..child_count).rev() {
            if let Some(child) = node.child(idx) {
                worklist.push(child);
            }
        }
    }
}

fn emit_call_node(
    node: Node,
    text: &str,
    base_offset: usize,
    caller_symbol: &Option<String>,
    calls: &mut Vec<ExtractedCall>,
    references: &mut Vec<ExtractedReference>,
) {
    let target_field = if node.kind() == "new_expression" {
        "constructor"
    } else {
        "function"
    };
    let Some(target) = node.child_by_field_name(target_field) else {
        return;
    };
    let Some((name_node, callee_name, receiver_expr)) = extract_call_target(target, text) else {
        return;
    };

    references.push(ExtractedReference {
        name: callee_name.clone(),
        kind: ReferenceKind::Call,
        span: offset_span(node_span(name_node), base_offset),
        enclosing_symbol: caller_symbol.clone(),
        assigned_to: None,
        receiver_expr: None,
    });
    calls.push(ExtractedCall {
        caller_symbol: caller_symbol.clone(),
        callee_name,
        receiver_expr,
        span: offset_span(node_span(node), base_offset),
    });
}

fn extract_call_target<'tree>(
    target: Node<'tree>,
    text: &str,
) -> Option<(Node<'tree>, String, Option<String>)> {
    if target.kind() == "member_expression" {
        let property = target.child_by_field_name("property")?;
        let (callee_name, inner_receiver) = split_call_target(property, text)?;
        let receiver = target
            .child_by_field_name("object")
            .and_then(|object| receiver_from(object, text))
            .or(inner_receiver);
        return Some((property, callee_name, receiver));
    }
    let (callee_name, receiver) = split_call_target(target, text)?;
    Some((target, callee_name, receiver))
}

fn offset_span(span: Span, base_offset: usize) -> Span {
    Span {
        start_byte: span.start_byte.saturating_add(base_offset),
        end_byte: span.end_byte.saturating_add(base_offset),
    }
}
