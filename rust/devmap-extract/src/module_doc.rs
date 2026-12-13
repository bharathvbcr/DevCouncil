//! File-level module docstring extraction and plain-text normalization.
//!
//! Captures the first plain-text sentence of a file's module-level doc comment
//! or docstring (`//!` / `/*!` in Rust, leading module docstring in Python,
//! package comment in Go, leading JSDoc in TypeScript/JavaScript), stripping
//! markdown links and bounding the result to [`DOC_SUMMARY_MAX_CHARS`] so
//! `repo_map.json` stays compact and deterministic.
//!
//! Normalization is ungated so `devmap-query` can apply the exact same sentence
//! bounding and markdown-link stripping to package manifest descriptions even
//! in `--no-default-features` embedder builds.

/// Maximum character length for a normalized module docstring or package
/// manifest description persisted into `Extraction` or `RepoInventory`.
pub const DOC_SUMMARY_MAX_CHARS: usize = 160;

/// Normalize raw doc comment or manifest description prose into a single,
/// bounded plain-text sentence.
///
/// - Stops at the first blank line (first paragraph) or fenced code block.
/// - Strips markdown links (`[label](url)`, `[label][ref]`, `` [`sym`] ``).
/// - Collapses whitespace to single spaces.
/// - Extracts the first sentence (ending in `.`, `!`, or `?` followed by
///   whitespace or end-of-string).
/// - Bounds the result to `max_chars` Unicode scalar values on a word boundary
///   when possible.
pub fn normalize_doc_sentence(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }

    let mut paragraph_lines: Vec<&str> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !paragraph_lines.is_empty() {
                break;
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            break;
        }
        // Skip markdown horizontal rules / section underlines.
        if trimmed.len() >= 3
            && (trimmed.chars().all(|c| c == '-')
                || trimmed.chars().all(|c| c == '=')
                || trimmed.chars().all(|c| c == '*'))
        {
            if !paragraph_lines.is_empty() {
                break;
            }
            continue;
        }
        // Strip leading markdown heading markers (`# Title` -> `Title`).
        let cleaned = trimmed.trim_start_matches('#').trim_start();
        if cleaned.is_empty() {
            continue;
        }
        paragraph_lines.push(cleaned);
    }

    if paragraph_lines.is_empty() {
        return None;
    }

    let joined = paragraph_lines.join(" ");
    let stripped = strip_markdown_links(&joined);
    let collapsed = collapse_whitespace(&stripped);
    if collapsed.is_empty() {
        return None;
    }

    let sentence = first_sentence(&collapsed);
    let bounded = truncate_chars(sentence, max_chars);
    let final_str = bounded.trim();
    if final_str.is_empty() {
        None
    } else {
        Some(final_str.to_string())
    }
}

/// Strip markdown inline links `[label](url)`, reference links `[label][ref]`,
/// and Rustdoc intra-doc links `[label]` / `` [`label`] `` down to `label`.
fn strip_markdown_links(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        // Markdown image `![alt](url)` -> `alt`
        if bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            if let Some((label, next)) = parse_bracket_link(input, i + 1) {
                out.push_str(label.trim_matches('`'));
                i = next;
                continue;
            }
        }
        if bytes[i] == b'[' {
            if let Some((label, next)) = parse_bracket_link(input, i) {
                out.push_str(label.trim_matches('`'));
                i = next;
                continue;
            }
        }
        // Bare angle-bracket autolink `<https://...>` -> drop URL.
        if bytes[i] == b'<' {
            let rest = &input[i + 1..];
            if rest.starts_with("http://") || rest.starts_with("https://") {
                if let Some(close) = rest.find('>') {
                    i = i + 1 + close + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Parse `[label](url)`, `[label][ref]`, or Rustdoc `` [`label`] `` starting at `[`.
fn parse_bracket_link(input: &str, start: usize) -> Option<(&str, usize)> {
    let rest = &input[start + 1..];
    let close_bracket = rest.find(']')?;
    let label = &rest[..close_bracket];
    // Avoid swallowing nested brackets or empty brackets.
    if label.is_empty() || label.contains('[') {
        return None;
    }
    let after_bracket = start + 1 + close_bracket + 1;
    let tail = &input[after_bracket..];

    // Inline link: `[label](url)`
    if let Some(after_open_paren) = tail.strip_prefix('(') {
        let mut depth = 1usize;
        for (offset, ch) in after_open_paren.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some((label, after_bracket + 1 + offset + 1));
                    }
                }
                _ => {}
            }
        }
        return None;
    }

    // Reference link: `[label][ref]`
    if let Some(after_open_ref) = tail.strip_prefix('[') {
        if let Some(close_ref) = after_open_ref.find(']') {
            return Some((label, after_bracket + 1 + close_ref + 1));
        }
    }

    // Rustdoc intra-doc link: `` [`Foo::bar`] ``
    if label.starts_with('`') && label.ends_with('`') && label.len() >= 2 {
        return Some((label, after_bracket));
    }

    None
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Extract the first sentence ending in `.`, `!`, or `?` followed by
/// whitespace or end-of-string.
fn first_sentence(input: &str) -> &str {
    let mut iter = input.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if matches!(ch, '.' | '!' | '?') {
            match iter.peek() {
                None => return &input[..idx + ch.len_utf8()],
                Some(&(_, next_ch)) if next_ch.is_whitespace() => {
                    // Do not split on common abbreviations like "e.g." or "i.e."
                    let prefix = &input[..idx + ch.len_utf8()];
                    if is_common_abbreviation(prefix) {
                        continue;
                    }
                    return prefix;
                }
                _ => {}
            }
        }
    }
    input
}

fn is_common_abbreviation(prefix: &str) -> bool {
    let lower = prefix.to_ascii_lowercase();
    lower.ends_with("e.g.") || lower.ends_with("i.e.") || lower.ends_with("etc.")
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let count = input.chars().count();
    if count <= max_chars {
        return input.to_string();
    }
    if max_chars <= 3 {
        return input.chars().take(max_chars).collect();
    }
    let limit = max_chars - 3;
    let byte_end = input
        .char_indices()
        .nth(limit)
        .map(|(idx, _)| idx)
        .unwrap_or(input.len());
    let slice = &input[..byte_end];
    let trimmed = match slice.rfind(char::is_whitespace) {
        Some(pos) if pos >= byte_end / 2 => slice[..pos].trim_end(),
        _ => slice.trim_end(),
    };
    format!("{trimmed}...")
}

/// Extract the first plain-text sentence of a file's module-level doc comment
/// or docstring from its parsed tree-sitter root node.
#[cfg(feature = "parse")]
pub fn extract_module_docstring(
    root: tree_sitter::Node,
    source: &str,
    lang: &str,
) -> Option<String> {
    let raw = match lang {
        "rust" => extract_rust_module_doc(root, source)?,
        "python" => extract_python_module_doc(root, source)?,
        "go" => extract_go_package_doc(root, source)?,
        "typescript" | "tsx" | "javascript" => extract_js_ts_module_doc(root, source)?,
        _ => return None,
    };
    normalize_doc_sentence(&raw, DOC_SUMMARY_MAX_CHARS)
}

#[cfg(feature = "parse")]
fn node_text<'a>(node: tree_sitter::Node, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}

#[cfg(feature = "parse")]
fn extract_rust_module_doc(root: tree_sitter::Node, source: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cursor = root.walk();
    let mut saw_doc = false;

    for child in root.children(&mut cursor) {
        let kind = child.kind();
        let text = node_text(child, source);
        match kind {
            "shebang" => continue,
            "inner_attribute_item" => {
                if saw_doc {
                    break;
                }
                continue;
            }
            "line_comment" => {
                if let Some(body) = text.strip_prefix("//!") {
                    saw_doc = true;
                    lines.push(body.strip_prefix(' ').unwrap_or(body).to_string());
                } else if saw_doc {
                    break;
                } else if text.starts_with("///") {
                    // Outer doc comment belongs to the next item, not the module.
                    break;
                } else {
                    // Plain `//` comment before module docs: skip if we haven't started.
                    continue;
                }
            }
            "block_comment" => {
                if text.starts_with("/*!") && text.ends_with("*/") && text.len() >= 5 {
                    if saw_doc {
                        break;
                    }
                    let inner = &text[3..text.len() - 2];
                    return Some(strip_block_comment_stars(inner));
                } else if saw_doc || text.starts_with("/**") {
                    break;
                } else {
                    continue;
                }
            }
            _ => break,
        }
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

#[cfg(feature = "parse")]
fn extract_python_module_doc(root: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() == "comment" {
            continue;
        }
        if child.kind() != "expression_statement" {
            return None;
        }
        let expr = child.named_child(0)?;
        if expr.kind() == "string" {
            return unquote_python_string(node_text(expr, source));
        }
        if expr.kind() == "concatenated_string" {
            let mut parts = Vec::new();
            let mut sc = expr.walk();
            for part in expr.named_children(&mut sc) {
                if part.kind() == "string" {
                    if let Some(unquoted) = unquote_python_string(node_text(part, source)) {
                        parts.push(unquoted);
                    }
                }
            }
            if !parts.is_empty() {
                return Some(parts.join(""));
            }
        }
        return None;
    }
    None
}

#[cfg(feature = "parse")]
fn unquote_python_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let quote_start = trimmed.find(['"', '\''])?;
    let prefix = &trimmed[..quote_start];
    // Skip f-strings or byte strings as module docstrings.
    if prefix
        .bytes()
        .any(|b| matches!(b.to_ascii_lowercase(), b'f' | b'b'))
    {
        return None;
    }
    let body = &trimmed[quote_start..];
    for delim in ["\"\"\"", "'''", "\"", "'"] {
        if body.len() >= delim.len() * 2 && body.starts_with(delim) && body.ends_with(delim) {
            return Some(body[delim.len()..body.len() - delim.len()].to_string());
        }
    }
    None
}

#[cfg(feature = "parse")]
fn extract_go_package_doc(root: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = root.walk();
    let children: Vec<tree_sitter::Node> = root.children(&mut cursor).collect();
    let pkg_idx = children.iter().position(|n| n.kind() == "package_clause")?;
    if pkg_idx == 0 {
        return None;
    }

    // Collect the contiguous comment block immediately preceding `package_clause`
    // (no blank line between comments and `package_clause`).
    let mut doc_nodes: Vec<tree_sitter::Node> = Vec::new();
    let mut next_start_row = children[pkg_idx].start_position().row;
    for node in children[..pkg_idx].iter().rev() {
        if node.kind() != "comment" {
            break;
        }
        let end_row = node.end_position().row;
        if end_row + 1 < next_start_row {
            break;
        }
        let text = node_text(*node, source).trim();
        if is_go_directive_comment(text) {
            break;
        }
        doc_nodes.push(*node);
        next_start_row = node.start_position().row;
    }

    if doc_nodes.is_empty() {
        return None;
    }
    doc_nodes.reverse();

    let mut lines = Vec::new();
    for node in doc_nodes {
        let text = node_text(node, source).trim();
        if let Some(rest) = text.strip_prefix("//") {
            lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if text.starts_with("/*") && text.ends_with("*/") && text.len() >= 4 {
            lines.push(strip_block_comment_stars(&text[2..text.len() - 2]));
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

#[cfg(feature = "parse")]
fn is_go_directive_comment(text: &str) -> bool {
    text.starts_with("//go:")
        || text.starts_with("// +build")
        || text.starts_with("//+build")
        || text.starts_with("// Code generated")
}

#[cfg(feature = "parse")]
fn extract_js_ts_module_doc(root: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        let kind = child.kind();
        if kind == "hash_bang_line" {
            continue;
        }
        if kind == "expression_statement" {
            let text = node_text(child, source).trim();
            if text == "'use strict';"
                || text == "\"use strict\";"
                || text == "'use strict'"
                || text == "\"use strict\""
            {
                continue;
            }
        }
        if kind == "comment" {
            let text = node_text(child, source).trim();
            if text.starts_with("/**")
                && !text.starts_with("/***")
                && text.ends_with("*/")
                && text.len() >= 5
            {
                let inner = &text[3..text.len() - 2];
                return Some(clean_jsdoc_body(inner));
            }
            // Non-JSDoc leading comment (e.g. license header or `//`): keep looking
            // only if it's a single-line directive like `// @ts-check` or `/// <reference>`.
            if text.starts_with("//") {
                continue;
            }
            return None;
        }
        // Hit first real statement without a leading JSDoc.
        return None;
    }
    None
}

#[cfg(feature = "parse")]
fn strip_block_comment_stars(inner: &str) -> String {
    inner
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix('*') {
                rest.strip_prefix(' ').unwrap_or(rest)
            } else {
                trimmed
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(feature = "parse")]
fn clean_jsdoc_body(inner: &str) -> String {
    let mut out = Vec::new();
    for line in inner.lines() {
        let trimmed = line.trim();
        let body = if let Some(rest) = trimmed.strip_prefix('*') {
            rest.strip_prefix(' ').unwrap_or(rest).trim()
        } else {
            trimmed
        };
        if let Some(rest) = body
            .strip_prefix("@fileoverview")
            .or_else(|| body.strip_prefix("@file"))
            .or_else(|| body.strip_prefix("@module"))
        {
            let rest = rest.trim();
            if !rest.is_empty() {
                out.push(rest.to_string());
            }
            continue;
        }
        if body.starts_with('@') {
            if !out.is_empty() {
                break;
            }
            continue;
        }
        out.push(body.to_string());
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_markdown_links_and_bounds_length() {
        let raw = "See [`AnalysisSummary`](https://example.com) and [the guide][ref]. Second sentence here.";
        assert_eq!(
            normalize_doc_sentence(raw, DOC_SUMMARY_MAX_CHARS),
            Some("See AnalysisSummary and the guide.".to_string())
        );

        let long = "A ".repeat(120);
        let bounded = normalize_doc_sentence(&long, 40).expect("bounded");
        assert!(bounded.chars().count() <= 40, "got: {bounded}");
        assert!(bounded.ends_with("..."), "got: {bounded}");
    }

    #[cfg(feature = "parse")]
    #[test]
    fn extracts_rust_module_docstring() {
        let src = "//! Static analysis passes for [DevMap](https://example.com).\n//! Second sentence ignored.\n\n/// Outer item doc.\npub fn run() {}\n";
        let ext = crate::extract_file("src/lib.rs", src);
        assert_eq!(
            ext.module_docstring.as_deref(),
            Some("Static analysis passes for DevMap.")
        );

        // Outer `///` comments are not module docstrings.
        let outer_only = "/// Item doc only.\npub fn run() {}\n";
        let ext_outer = crate::extract_file("src/only.rs", outer_only);
        assert_eq!(ext_outer.module_docstring, None);
    }

    #[cfg(feature = "parse")]
    #[test]
    fn extracts_python_module_docstring() {
        let src = "#!/usr/bin/env python3\n\"\"\"Orchestrates [DevCouncil](https://example.com) runs.\n\nMore details.\n\"\"\"\n\ndef main():\n    pass\n";
        let ext = crate::extract_file("pkg/runner.py", src);
        assert_eq!(
            ext.module_docstring.as_deref(),
            Some("Orchestrates DevCouncil runs.")
        );
    }

    #[cfg(feature = "parse")]
    #[test]
    fn extracts_go_package_comment() {
        let src = "//go:build linux\n\n// Package proc runs bounded subprocesses with deadlines.\n// Additional details.\npackage proc\n\nfunc Run() {}\n";
        let ext = crate::extract_file("internal/proc/proc.go", src);
        assert_eq!(
            ext.module_docstring.as_deref(),
            Some("Package proc runs bounded subprocesses with deadlines.")
        );
    }

    #[cfg(feature = "parse")]
    #[test]
    fn extracts_typescript_and_javascript_leading_jsdoc() {
        let ts = "/**\n * @fileoverview Renders the [code map](https://example.com) view.\n * @module map\n */\nexport function render() {}\n";
        let ext_ts = crate::extract_file("src/map.ts", ts);
        assert_eq!(
            ext_ts.module_docstring.as_deref(),
            Some("Renders the code map view.")
        );

        let js = "/** Formats CLI output tables. Extra details. */\nexport function fmt() {}\n";
        let ext_js = crate::extract_file("src/fmt.js", js);
        assert_eq!(
            ext_js.module_docstring.as_deref(),
            Some("Formats CLI output tables.")
        );
    }
}
