//! Tree-sitter AST classification of changed line ranges and non-code path
//! detection for dual-revision blast attribution.
//!
//! Replaces lexical line scanning with real syntax-tree inspection:
//! - Pure whitespace/trivia -> [`AstRangeClassification::Whitespace`]
//! - Standalone comments -> [`AstRangeClassification::Comment`]
//! - Non-re-export, non-side-effect imports -> [`AstRangeClassification::Import`]
//! - Modified decorators/attributes, attached doc comments, TypeScript overload
//!   signatures, or declarations -> [`AstRangeClassification::OwnedBy`]
//! - Anything else (including parse errors, side-effect imports, re-exports,
//!   or budget exhaustion) -> [`AstRangeClassification::Unclassified`] (fail closed).

use std::path::Path;

#[cfg(feature = "parse")]
use std::time::Duration;

#[cfg(feature = "parse")]
use tree_sitter::Node;

#[cfg(feature = "parse")]
use crate::model::{ExtractedSymbol, LineIndex, ParseOutcome, Span};

/// An AST declaration owner that a changed line range attaches to (e.g. via a
/// modified decorator/attribute, an adjacent doc comment, or a TypeScript
/// overload signature).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AstOwnerSpan {
    /// Bare declaration name when available (best-effort; empty if anonymous).
    pub name: String,
    /// 1-based inclusive start line of the owning declaration.
    pub start_line: u32,
    /// 1-based inclusive end line of the owning declaration.
    pub end_line: u32,
    pub start_byte: usize,
    pub end_byte: usize,
}

/// Tree-sitter classification of a 1-based inclusive line range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AstRangeClassification {
    /// Pure blank lines / whitespace trivia.
    Whitespace,
    /// Standalone comments (not attached doc comments of a declaration).
    Comment,
    /// Non-re-export, non-side-effect import statements (with optional
    /// comments/whitespace).
    Import,
    /// One or more AST declaration owners that the changed lines belong to.
    OwnedBy(Vec<AstOwnerSpan>),
    /// Executable/declarative code outside any recognized owner, side-effect
    /// import, re-export, parse error, or parse refusal — fail closed.
    Unclassified,
}

/// Whether `path` is a non-code documentation, data, or configuration file
/// whose absence from the symbol graph is expected (e.g. Markdown, JSON, YAML,
/// lockfiles, images, plain text).
pub fn is_non_code_path(path: &str) -> bool {
    let p = Path::new(path);
    let file_name = p
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        file_name.as_str(),
        "license"
            | "license.md"
            | "license.txt"
            | "copying"
            | "notice"
            | "changelog"
            | "changelog.md"
            | "readme"
            | "readme.md"
            | "authors"
            | "codeowners"
            | ".gitignore"
            | ".gitattributes"
            | ".dockerignore"
            | ".editorconfig"
            | ".npmrc"
            | ".nvmrc"
            | ".prettierrc"
            | "cargo.lock"
            | "package-lock.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "poetry.lock"
            | "go.sum"
            | "gemfile.lock"
            | "composer.lock"
            | "flake.lock"
    ) {
        return true;
    }

    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if let Some(ext) = ext.as_deref() {
        if matches!(
            ext,
            "md" | "markdown"
                | "mdx"
                | "txt"
                | "rst"
                | "adoc"
                | "asciidoc"
                | "org"
                | "json"
                | "jsonc"
                | "json5"
                | "jsonl"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "lock"
                | "csv"
                | "tsv"
                | "xml"
                | "svg"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "ico"
                | "pdf"
                | "woff"
                | "woff2"
                | "ttf"
                | "eot"
                | "snap"
                | "patch"
                | "diff"
                | "env"
                | "example"
                | "sample"
        ) {
            return true;
        }
    }

    let lang = crate::languages::detect_language(p);
    matches!(
        lang,
        "markdown" | "json" | "yaml" | "toml" | "xml" | "csv" | "text" | "ini"
    )
}

/// Extract indexed symbols from an in-memory source blob (e.g. a `since`
/// pre-image blob) under `budget`. Returns `None` if parsing failed or no
/// grammar is linked for `file_path`.
#[cfg(feature = "parse")]
pub fn extract_symbols_from_source(
    file_path: &str,
    source: &str,
    budget: Duration,
) -> Option<Vec<ExtractedSymbol>> {
    if budget.is_zero() {
        return None;
    }
    let lang = crate::languages::detect_language(Path::new(file_path));
    if lang == "unknown" {
        return None;
    }
    let ext = crate::treesitter::extract_treesitter_with_budget(file_path, lang, source, budget);
    if matches!(ext.parse_outcome, ParseOutcome::Failed { .. }) {
        return None;
    }
    Some(ext.symbols)
}

/// Classify a 1-based inclusive line range `[start_line, end_line]` in `source`
/// using the tree-sitter AST for `file_path`.
#[cfg(feature = "parse")]
pub fn classify_range_ast(
    file_path: &str,
    source: &str,
    start_line: u32,
    end_line: u32,
    budget: Duration,
) -> AstRangeClassification {
    if start_line == 0 || end_line < start_line {
        return AstRangeClassification::Unclassified;
    }
    let Some((range_start, range_end)) = line_range_to_byte_span(source, start_line, end_line)
    else {
        return AstRangeClassification::Unclassified;
    };
    if source
        .get(range_start..range_end)
        .is_some_and(|slice| slice.trim().is_empty())
    {
        return AstRangeClassification::Whitespace;
    }
    let lang = crate::languages::detect_language(Path::new(file_path));
    let Some(tree) = crate::treesitter::parse_tree_with_budget(lang, source, budget) else {
        return AstRangeClassification::Unclassified;
    };
    let root = tree.root_node();
    if has_error_in_range(root, range_start, range_end) {
        return AstRangeClassification::Unclassified;
    }

    let line_index = LineIndex::new(source);
    let mut owners: Vec<AstOwnerSpan> = Vec::new();
    let mut saw_comment = false;
    let mut saw_import = false;

    if !classify_overlapping_children(
        root,
        source,
        lang,
        range_start,
        range_end,
        &line_index,
        &mut owners,
        &mut saw_comment,
        &mut saw_import,
    ) {
        return AstRangeClassification::Unclassified;
    }

    if !owners.is_empty() {
        owners.sort_by_key(|o| (o.start_byte, o.end_byte));
        owners.dedup_by_key(|o| (o.start_byte, o.end_byte));
        AstRangeClassification::OwnedBy(owners)
    } else if saw_import {
        AstRangeClassification::Import
    } else if saw_comment {
        AstRangeClassification::Comment
    } else {
        AstRangeClassification::Whitespace
    }
}

#[cfg(feature = "parse")]
fn line_range_to_byte_span(source: &str, start_line: u32, end_line: u32) -> Option<(usize, usize)> {
    let mut start_byte = None;
    let mut end_byte = None;
    let mut offset = 0usize;
    for (idx, line) in source.split_inclusive('\n').enumerate() {
        let line_no = u32::try_from(idx + 1).ok()?;
        let line_end = offset + line.len();
        if line_no == start_line {
            start_byte = Some(offset);
        }
        if line_no == end_line {
            end_byte = Some(line_end);
            break;
        }
        offset = line_end;
    }
    let s = start_byte?;
    let e = end_byte.unwrap_or(source.len());
    (s <= e && e <= source.len()).then_some((s, e))
}

#[cfg(feature = "parse")]
fn has_error_in_range(node: Node<'_>, range_start: usize, range_end: usize) -> bool {
    if !node.has_error() && !node.is_error() && !node.is_missing() {
        return false;
    }
    if node.end_byte() <= range_start || node.start_byte() >= range_end {
        return false;
    }
    if node.is_error() || node.is_missing() {
        return true;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if has_error_in_range(child, range_start, range_end) {
            return true;
        }
    }
    false
}

#[cfg(feature = "parse")]
#[allow(clippy::too_many_arguments)]
fn classify_overlapping_children(
    container: Node<'_>,
    source: &str,
    lang: &str,
    range_start: usize,
    range_end: usize,
    line_index: &LineIndex,
    owners: &mut Vec<AstOwnerSpan>,
    saw_comment: &mut bool,
    saw_import: &mut bool,
) -> bool {
    let mut cursor = container.walk();
    let children: Vec<Node<'_>> = container.children(&mut cursor).collect();
    for (idx, &child) in children.iter().enumerate() {
        if child.end_byte() <= range_start || child.start_byte() >= range_end {
            continue;
        }
        let kind = child.kind();
        if !child.is_named() {
            // Anonymous punctuation/delimiters (e.g. `;`, `,`, `{`, `}`):
            // check if the slice inside the range is pure whitespace or benign
            // punctuation.
            let text = node_text(child, source).trim();
            if text.is_empty() || matches!(text, ";" | ",") {
                continue;
            }
            return false;
        }

        // 1. Comments (standalone or attached doc comment)
        if is_comment_kind(kind) {
            if lang == "go" {
                let trimmed = node_text(child, source).trim_start();
                if trimmed.starts_with("//go:") || trimmed.starts_with("// +build") {
                    return false;
                }
            }
            if is_attached_doc_comment(child, &children, idx, source, lang) {
                if let Some(owner) =
                    following_declaration_owner(&children, idx + 1, source, lang, line_index)
                {
                    owners.push(owner);
                    continue;
                }
            }
            *saw_comment = true;
            continue;
        }

        // 2. Decorators / attributes sitting as siblings before a declaration
        if is_attribute_or_decorator_kind(kind) {
            if let Some(owner) =
                following_declaration_owner(&children, idx + 1, source, lang, line_index)
            {
                owners.push(owner);
                continue;
            }
            return false;
        }

        // 3. Python `decorated_definition`: maps decorators and inner def to
        //    the inner declaration.
        if kind == "decorated_definition" {
            if let Some(inner) = child.child_by_field_name("definition") {
                owners.push(owner_span_of(inner, source, line_index));
                continue;
            }
            return false;
        }

        // 4. JS/TS `export_statement`: if it wraps a declaration (or decorator +
        //    declaration), map to that declaration; bare re-exports fail closed.
        if kind == "export_statement" {
            if let Some(decl) = child.child_by_field_name("declaration") {
                owners.push(owner_span_of(decl, source, line_index));
                continue;
            }
            return false;
        }

        // 5. TypeScript overload signature immediately preceding its
        //    implementation (`function_signature` -> `function_declaration`).
        if kind == "function_signature" {
            let sig_name = child
                .child_by_field_name("name")
                .map(|n| node_text(n, source))
                .unwrap_or_default();
            if !sig_name.is_empty() {
                if let Some(owner) =
                    find_following_ts_impl(&children, idx + 1, sig_name, source, line_index)
                {
                    owners.push(owner);
                    continue;
                }
            }
            return false;
        }

        // 6. Imports (non-re-export, non-side-effect)
        if is_benign_import_node(child, source, lang, range_start, range_end) {
            *saw_import = true;
            continue;
        }

        // 7. Container blocks (e.g. `class_body`, `declaration_list`,
        //    `block`, `mod_item` body, `impl_item` body, `preproc_ifdef`,
        //    `linkage_specification`): recurse into children so doc comments,
        //    decorators, and methods inside a class/impl/extern block are
        //    mapped to their inner AST owners!
        if is_transparent_container(kind) {
            if !classify_overlapping_children(
                child,
                source,
                lang,
                range_start,
                range_end,
                line_index,
                owners,
                saw_comment,
                saw_import,
            ) {
                return false;
            }
            continue;
        }

        // 8. A declaration node itself (e.g. a modifier/annotation on a
        //    declaration whose body starts on a later line).
        if is_declaration_kind(kind) {
            // If the range is strictly inside a class/impl/namespace body,
            // recurse into its body so we map to the member rather than the
            // whole class when possible.
            if let Some(body) = child.child_by_field_name("body") {
                if range_start >= body.start_byte()
                    && range_end <= body.end_byte()
                    && classify_overlapping_children(
                        body,
                        source,
                        lang,
                        range_start,
                        range_end,
                        line_index,
                        owners,
                        saw_comment,
                        saw_import,
                    )
                {
                    continue;
                }
            }
            owners.push(owner_span_of(child, source, line_index));
            continue;
        }

        // 9. Anything else fails closed.
        return false;
    }
    true
}

#[cfg(feature = "parse")]
fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}

#[cfg(feature = "parse")]
fn is_comment_kind(kind: &str) -> bool {
    matches!(
        kind,
        "comment"
            | "line_comment"
            | "block_comment"
            | "multiline_comment"
            | "documentation_comment"
            | "doc_comment"
            | "shebang"
    )
}

#[cfg(feature = "parse")]
fn is_attribute_or_decorator_kind(kind: &str) -> bool {
    matches!(
        kind,
        "attribute_item"
            | "decorator"
            | "annotation"
            | "marker_annotation"
            | "attribute"
            | "attribute_specifier"
            | "attribute_declaration"
    )
}

#[cfg(feature = "parse")]
fn is_declaration_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "function_definition"
            | "function_declaration"
            | "method_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "compact_constructor_declaration"
            | "struct_item"
            | "struct_specifier"
            | "enum_item"
            | "enum_specifier"
            | "enum_declaration"
            | "trait_item"
            | "impl_item"
            | "class_definition"
            | "class_declaration"
            | "class_specifier"
            | "interface_declaration"
            | "protocol_declaration"
            | "record_declaration"
            | "object_declaration"
            | "type_item"
            | "type_alias"
            | "type_alias_declaration"
            | "type_alias_statement"
            | "type_declaration"
            | "type_definition"
            | "alias_declaration"
            | "const_item"
            | "static_item"
            | "const_declaration"
            | "var_declaration"
            | "macro_definition"
            | "preproc_def"
            | "preproc_function_def"
            | "property_declaration"
            | "field_declaration"
            | "constant_declaration"
            | "lexical_declaration"
            | "variable_declaration"
            | "declaration"
            | "mod_item"
    )
}

#[cfg(feature = "parse")]
fn is_transparent_container(kind: &str) -> bool {
    matches!(
        kind,
        "declaration_list"
            | "class_body"
            | "enum_class_body"
            | "protocol_body"
            | "interface_body"
            | "linkage_specification"
            | "namespace_definition"
            | "preproc_if"
            | "preproc_ifdef"
            | "preproc_else"
            | "preproc_elif"
            | "preproc_elifdef"
            | "program"
            | "source_file"
            | "translation_unit"
            | "module"
    )
}

#[cfg(feature = "parse")]
fn is_attached_doc_comment(
    comment: Node<'_>,
    siblings: &[Node<'_>],
    idx: usize,
    source: &str,
    lang: &str,
) -> bool {
    let text = node_text(comment, source).trim_start();
    let is_doc_style = text.starts_with("///")
        || text.starts_with("/**")
        || (lang == "go" && text.starts_with("//"));
    if !is_doc_style {
        return false;
    }
    // Must not be separated from the following doc-comment/attribute/declaration
    // by a blank line.
    let mut prev_end_row = comment.end_position().row;
    for &sib in &siblings[idx + 1..] {
        if !sib.is_named() {
            continue;
        }
        let gap_lines = sib.start_position().row.saturating_sub(prev_end_row);
        if gap_lines > 1 {
            return false;
        }
        let k = sib.kind();
        if is_comment_kind(k) || is_attribute_or_decorator_kind(k) {
            prev_end_row = sib.end_position().row;
            continue;
        }
        return is_declaration_kind(k)
            || k == "decorated_definition"
            || (k == "export_statement" && sib.child_by_field_name("declaration").is_some());
    }
    false
}

#[cfg(feature = "parse")]
fn following_declaration_owner(
    siblings: &[Node<'_>],
    start_idx: usize,
    source: &str,
    _lang: &str,
    line_index: &LineIndex,
) -> Option<AstOwnerSpan> {
    for &sib in &siblings[start_idx..] {
        if !sib.is_named() {
            continue;
        }
        let k = sib.kind();
        if is_comment_kind(k) || is_attribute_or_decorator_kind(k) {
            continue;
        }
        if k == "decorated_definition" {
            let inner = sib.child_by_field_name("definition")?;
            return Some(owner_span_of(inner, source, line_index));
        }
        if k == "export_statement" {
            let inner = sib.child_by_field_name("declaration")?;
            return Some(owner_span_of(inner, source, line_index));
        }
        if is_declaration_kind(k) {
            return Some(owner_span_of(sib, source, line_index));
        }
        return None;
    }
    None
}

#[cfg(feature = "parse")]
fn find_following_ts_impl(
    siblings: &[Node<'_>],
    start_idx: usize,
    name: &str,
    source: &str,
    line_index: &LineIndex,
) -> Option<AstOwnerSpan> {
    for &sib in &siblings[start_idx..] {
        if !sib.is_named() {
            continue;
        }
        let k = sib.kind();
        if is_comment_kind(k) || k == "function_signature" {
            continue;
        }
        let decl = if k == "export_statement" {
            sib.child_by_field_name("declaration")?
        } else {
            sib
        };
        if decl.kind() == "function_declaration" {
            let decl_name = decl
                .child_by_field_name("name")
                .map(|n| node_text(n, source))
                .unwrap_or_default();
            if decl_name == name {
                return Some(owner_span_of(decl, source, line_index));
            }
        }
        return None;
    }
    None
}

#[cfg(feature = "parse")]
fn is_benign_import_node(
    node: Node<'_>,
    source: &str,
    lang: &str,
    range_start: usize,
    range_end: usize,
) -> bool {
    match node.kind() {
        // Rust `use foo::bar;`: benign unless `pub use` (re-export).
        "use_declaration" => {
            let mut cursor = node.walk();
            let has_vis = node
                .named_children(&mut cursor)
                .any(|c| c.kind() == "visibility_modifier");
            !has_vis
        }
        // Go `import (...)` or `import "fmt"`: benign unless any overlapping
        // `import_spec` is a blank side-effect import (`_ "pkg"`).
        "import_declaration" if lang == "go" => {
            !go_import_has_blank_in_range(node, source, range_start, range_end)
        }
        // Java / Swift `import_declaration`
        "import_declaration" => true,
        // Python `import x` / `from x import y`
        "import_statement" if lang == "python" => true,
        "import_from_statement" => true,
        // JS/TS `import ... from '...'`: benign only if it has an
        // `import_clause` (bare `import './side-effect'` is a side-effect
        // import and must fail closed).
        "import_statement" if matches!(lang, "javascript" | "typescript" | "tsx") => {
            let mut cursor = node.walk();
            let has_clause = node
                .named_children(&mut cursor)
                .any(|c| c.kind() == "import_clause");
            has_clause
        }
        // Kotlin `import_list` / `import_header`
        "import_list" | "import_header" => true,
        // C/C++ `#include <...>`
        "preproc_include" => true,
        _ => false,
    }
}

#[cfg(feature = "parse")]
fn go_import_has_blank_in_range(
    node: Node<'_>,
    source: &str,
    range_start: usize,
    range_end: usize,
) -> bool {
    if node.end_byte() <= range_start || node.start_byte() >= range_end {
        return false;
    }
    if node.kind() == "import_spec" {
        if let Some(name) = node.child_by_field_name("name") {
            if node_text(name, source).trim() == "_" {
                return true;
            }
        }
        return false;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if go_import_has_blank_in_range(child, source, range_start, range_end) {
            return true;
        }
    }
    false
}

#[cfg(feature = "parse")]
fn owner_span_of(node: Node<'_>, source: &str, line_index: &LineIndex) -> AstOwnerSpan {
    let span = Span {
        start_byte: node.start_byte(),
        end_byte: node.end_byte(),
    };
    let (start_line, end_line) = line_index.line_range(&span);
    let end_line = end_line.max(start_line);
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();
    AstOwnerSpan {
        name,
        start_line,
        end_line,
        start_byte: span.start_byte,
        end_byte: span.end_byte,
    }
}
