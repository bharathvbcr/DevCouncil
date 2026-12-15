//! Reproducible doc-comment query generator and comment-stripped corpus builder.
//!
//! Extracts file-level doc comments from Rust (`.rs`), Go (`.go`), Python (`.py`),
//! and TypeScript/JavaScript (`.ts`, `.tsx`, `.js`, `.mjs`) source files, builds a
//! comment-stripped copy of the corpus where each extracted doc comment is replaced
//! with whitespace (preserving line breaks), and emits standard `rank-eval` JSONL
//! queries (`{"id","query","relevant":[path],"source":"doc-comment"}`).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::Path;

use crate::corpus::is_excluded_ground_truth;
use crate::metrics::Rng;

pub const MIN_WORDS: usize = 4;
pub const MAX_QUERY_BYTES: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedDoc {
    pub query: String,
    pub span: Range<usize>,
}

#[derive(Debug, Clone)]
pub struct DocQuery {
    pub id: String,
    pub path: String,
    pub query: String,
    pub span: Range<usize>,
}

/// Extract a file-level doc comment and its byte span in `src` based on file extension.
pub fn extract_file_doc(path: &str, src: &str) -> Option<ExtractedDoc> {
    let lower = path.to_ascii_lowercase();
    let extracted = if lower.ends_with(".rs") {
        extract_rust_doc(src)
    } else if lower.ends_with(".go") {
        extract_go_doc(src)
    } else if lower.ends_with(".py") {
        extract_python_doc(src)
    } else if lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".js")
        || lower.ends_with(".mjs")
    {
        extract_js_ts_doc(src)
    } else {
        None
    }?;
    let query = normalize_query(&extracted.query)?;
    Some(ExtractedDoc {
        query,
        span: extracted.span,
    })
}

fn normalize_query(raw: &str) -> Option<String> {
    let collapsed: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    if collapsed.is_empty() || is_boilerplate_header(&collapsed) {
        return None;
    }
    let truncated = truncate_words(&collapsed, MAX_QUERY_BYTES);
    if truncated.split_whitespace().count() < MIN_WORDS {
        return None;
    }
    Some(truncated)
}

fn truncate_words(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        if idx > max_bytes {
            break;
        }
        if ch.is_whitespace() {
            end = idx;
        }
    }
    if end == 0 {
        // Fallback to char boundary <= max_bytes
        s.char_indices()
            .take_while(|(i, _)| *i <= max_bytes)
            .last()
            .map(|(i, _)| s[..i].to_string())
            .unwrap_or_default()
    } else {
        s[..end].trim().to_string()
    }
}

fn is_boilerplate_header(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.starts_with("copyright")
        || lower.starts_with("spdx-license-identifier")
        || lower.starts_with("licensed under")
        || lower.starts_with("code generated")
        || lower.starts_with("do not edit")
        || lower.starts_with("@generated")
        || lower.contains("apache license, version")
        || lower.contains("mit license")
        || lower.contains("all rights reserved")
        || lower.starts_with("go:build")
        || lower.starts_with("+build")
}

/// Rust: leading `//!` inner doc lines or `/*! ... */` block at top of file
/// (allowing leading blank lines and `#![...]` attributes before/around).
fn extract_rust_doc(src: &str) -> Option<ExtractedDoc> {
    let bytes = src.as_bytes();
    let mut pos = skip_utf8_bom(src);
    while pos < bytes.len() {
        let line_start = pos;
        let line_end = find_line_end(src, pos);
        let line = &src[line_start..line_end];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            pos = next_line_start(src, line_end);
            continue;
        }
        if trimmed.starts_with("//!") {
            let span_start = line_start;
            let mut span_end = line_end;
            let mut lines = Vec::new();
            let mut cur = line_start;
            while cur < bytes.len() {
                let le = find_line_end(src, cur);
                let t = src[cur..le].trim();
                if let Some(rest) = t.strip_prefix("//!") {
                    lines.push(rest.trim());
                    span_end = le;
                    cur = next_line_start(src, le);
                } else {
                    break;
                }
            }
            return Some(ExtractedDoc {
                query: lines.join(" "),
                span: span_start..span_end,
            });
        }
        if let Some(rel) = line.find("/*!") {
            let span_start = line_start + rel;
            let after = &src[span_start + 3..];
            let close = after.find("*/")?;
            let body = &after[..close];
            let span_end = span_start + 3 + close + 2;
            return Some(ExtractedDoc {
                query: clean_block_comment(body),
                span: span_start..span_end,
            });
        }
        break;
    }
    None
}

/// Go: package doc comment (`//` lines or `/* ... */`) immediately preceding `package <name>`.
fn extract_go_doc(src: &str) -> Option<ExtractedDoc> {
    let mut pos = skip_utf8_bom(src);
    let mut pending_lines: Vec<String> = Vec::new();
    let mut pending_span: Option<Range<usize>> = None;

    while pos < src.len() {
        let line_start = pos;
        let line_end = find_line_end(src, pos);
        let line = &src[line_start..line_end];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            pending_lines.clear();
            pending_span = None;
            pos = next_line_start(src, line_end);
            continue;
        }
        if trimmed.starts_with("package ") {
            let span = pending_span?;
            return Some(ExtractedDoc {
                query: pending_lines.join(" "),
                span,
            });
        }
        if let Some(rest) = trimmed.strip_prefix("//") {
            let text = rest.trim();
            if text.starts_with("go:build") || text.starts_with("+build") {
                pending_lines.clear();
                pending_span = None;
            } else {
                pending_lines.push(text.to_string());
                pending_span = Some(match pending_span {
                    Some(r) => r.start..line_end,
                    None => line_start..line_end,
                });
            }
            pos = next_line_start(src, line_end);
            continue;
        }
        if let Some(rel) = line.find("/*") {
            let span_start = line_start + rel;
            let after = &src[span_start + 2..];
            let close = after.find("*/")?;
            let body = &after[..close];
            let span_end = span_start + 2 + close + 2;
            let cleaned = clean_block_comment(body);
            pending_lines.clear();
            pending_lines.push(cleaned);
            pending_span = Some(span_start..span_end);
            pos = next_line_start(src, span_end);
            continue;
        }
        break;
    }
    None
}

/// Python: top-of-file module docstring (`"""..."""` or `'''...'''`), allowing
/// leading shebang, encoding/hash comments, and blank lines.
fn extract_python_doc(src: &str) -> Option<ExtractedDoc> {
    let mut pos = skip_utf8_bom(src);
    while pos < src.len() {
        let line_start = pos;
        let line_end = find_line_end(src, pos);
        let trimmed = src[line_start..line_end].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            pos = next_line_start(src, line_end);
            continue;
        }
        let raw_line = &src[line_start..];
        let ws = raw_line.len() - raw_line.trim_start().len();
        let start = line_start + ws;
        let rest = &src[start..];
        let (prefix_len, quote) = if rest.starts_with("\"\"\"") {
            (0, "\"\"\"")
        } else if rest.starts_with("'''") {
            (0, "'''")
        } else if rest.starts_with("r\"\"\"") || rest.starts_with("R\"\"\"") {
            (1, "\"\"\"")
        } else if rest.starts_with("r'''") || rest.starts_with("R'''") {
            (1, "'''")
        } else {
            return None;
        };
        let body_start = start + prefix_len + 3;
        let close_rel = src[body_start..].find(quote)?;
        let body = &src[body_start..body_start + close_rel];
        let span_end = body_start + close_rel + 3;
        return Some(ExtractedDoc {
            query: body.to_string(),
            span: start..span_end,
        });
    }
    None
}

/// TypeScript / JavaScript: leading `/** ... */` JSDoc block or leading `//` comment block.
fn extract_js_ts_doc(src: &str) -> Option<ExtractedDoc> {
    let mut pos = skip_utf8_bom(src);
    while pos < src.len() {
        let line_start = pos;
        let line_end = find_line_end(src, pos);
        let line = &src[line_start..line_end];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("#!") {
            pos = next_line_start(src, line_end);
            continue;
        }
        if let Some(rel) = line.find("/**") {
            let span_start = line_start + rel;
            let after = &src[span_start + 3..];
            let close = after.find("*/")?;
            let body = &after[..close];
            let span_end = span_start + 3 + close + 2;
            return Some(ExtractedDoc {
                query: clean_block_comment(body),
                span: span_start..span_end,
            });
        }
        if trimmed.starts_with("//") {
            let span_start = line_start;
            let mut span_end = line_end;
            let mut lines = Vec::new();
            let mut cur = line_start;
            while cur < src.len() {
                let le = find_line_end(src, cur);
                let t = src[cur..le].trim();
                if let Some(rest) = t.strip_prefix("//") {
                    let text = rest.trim();
                    if !text.starts_with("@ts-") && !text.starts_with("eslint-") {
                        lines.push(text);
                    }
                    span_end = le;
                    cur = next_line_start(src, le);
                } else {
                    break;
                }
            }
            if lines.is_empty() {
                return None;
            }
            return Some(ExtractedDoc {
                query: lines.join(" "),
                span: span_start..span_end,
            });
        }
        break;
    }
    None
}

fn clean_block_comment(body: &str) -> String {
    body.lines()
        .map(|l| l.trim().trim_start_matches('*').trim())
        .filter(|l| !l.is_empty() && !l.starts_with('@'))
        .collect::<Vec<_>>()
        .join(" ")
}

fn skip_utf8_bom(s: &str) -> usize {
    if s.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    }
}

fn find_line_end(s: &str, start: usize) -> usize {
    s[start..]
        .find('\n')
        .map(|rel| start + rel)
        .unwrap_or(s.len())
}

fn next_line_start(s: &str, line_end: usize) -> usize {
    if line_end < s.len() && s.as_bytes()[line_end] == b'\n' {
        line_end + 1
    } else {
        line_end
    }
}

/// Replace `span` with spaces while preserving `\n` bytes so line numbers stay identical.
pub fn strip_span(src: &str, span: &Range<usize>) -> String {
    let mut out = String::with_capacity(src.len());
    out.push_str(&src[..span.start]);
    for b in src[span.start..span.end].bytes() {
        if b == b'\n' {
            out.push('\n');
        } else {
            out.push(' ');
        }
    }
    out.push_str(&src[span.end..]);
    out
}

/// Select up to `max_queries` deterministic doc-comment queries from `corpus_files` under `root`.
pub fn generate(
    root: &Path,
    corpus_files: &[String],
    max_queries: usize,
    seed: u64,
) -> Result<Vec<DocQuery>, String> {
    let mut sorted: Vec<&String> = corpus_files.iter().collect();
    sorted.sort();
    sorted.dedup();

    let mut candidates = Vec::new();
    let mut seen_queries: HashSet<String> = HashSet::new();
    for path in sorted {
        if is_excluded_ground_truth(path) {
            continue;
        }
        let full = root.join(path);
        let Ok(src) = fs::read_to_string(&full) else {
            continue;
        };
        let Some(doc) = extract_file_doc(path, &src) else {
            continue;
        };
        if !seen_queries.insert(doc.query.to_ascii_lowercase()) {
            continue;
        }
        candidates.push((path.clone(), doc));
    }

    // Deterministic Fisher-Yates shuffle when we have more than max_queries,
    // then sort the chosen subset by path for stable IDs.
    if candidates.len() > max_queries && max_queries > 0 {
        let mut rng = Rng::new(seed);
        for i in (1..candidates.len()).rev() {
            let j = rng.below(i + 1);
            candidates.swap(i, j);
        }
        candidates.truncate(max_queries);
        candidates.sort_by(|a, b| a.0.cmp(&b.0));
    }

    Ok(candidates
        .into_iter()
        .enumerate()
        .map(|(i, (path, doc))| DocQuery {
            id: format!("d{:04}", i + 1),
            path,
            query: doc.query,
            span: doc.span,
        })
        .collect())
}

/// Copy `corpus_files` from `root` to `out_dir`, stripping the extracted doc-comment
/// spans from every queried file so the query text cannot match verbatim.
pub fn write_stripped_corpus(
    root: &Path,
    corpus_files: &[String],
    queries: &[DocQuery],
    out_dir: &Path,
) -> Result<(), String> {
    if out_dir.exists() {
        fs::remove_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    }
    fs::create_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;

    let stripped_map: BTreeMap<&str, &Range<usize>> =
        queries.iter().map(|q| (q.path.as_str(), &q.span)).collect();

    for rel in corpus_files {
        let src_path = root.join(rel);
        let dst_path = out_dir.join(rel);
        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        if let Some(span) = stripped_map.get(rel.as_str()) {
            let src = fs::read_to_string(&src_path)
                .map_err(|e| format!("{}: {e}", src_path.display()))?;
            let stripped = strip_span(&src, span);
            fs::write(&dst_path, stripped).map_err(|e| format!("{}: {e}", dst_path.display()))?;
        } else if src_path.is_file() {
            fs::copy(&src_path, &dst_path)
                .map_err(|e| format!("{} -> {}: {e}", src_path.display(), dst_path.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_rust_inner_doc_and_strips_preserving_lines() {
        let src = "//! Ranked search over BM25 inverted postings.\n//! Supports incremental updates.\n\nfn main() {}\n";
        let doc = extract_file_doc("src/lexical.rs", src).expect("rust doc");
        assert_eq!(
            doc.query,
            "Ranked search over BM25 inverted postings. Supports incremental updates."
        );
        let stripped = strip_span(src, &doc.span);
        assert!(!stripped.contains("BM25"));
        assert!(stripped.contains("fn main() {}"));
        assert_eq!(stripped.lines().count(), src.lines().count());
    }

    #[test]
    fn extracts_go_package_doc_and_skips_build_tags() {
        let src = "//go:build linux\n\n// Package lease coordinates exclusive task locks across agents.\npackage lease\n";
        let doc = extract_file_doc("pkg/lease.go", src).expect("go doc");
        assert_eq!(
            doc.query,
            "Package lease coordinates exclusive task locks across agents."
        );
        let stripped = strip_span(src, &doc.span);
        assert!(!stripped.contains("exclusive task locks"));
        assert!(stripped.contains("package lease"));
    }

    #[test]
    fn extracts_python_module_docstring() {
        let src = "#!/usr/bin/env python3\n# -*- coding: utf-8 -*-\n\"\"\"Resolve package dependency graphs from lockfiles.\"\"\"\n\ndef resolve():\n    pass\n";
        let doc = extract_file_doc("src/resolve.py", src).expect("py doc");
        assert_eq!(
            doc.query,
            "Resolve package dependency graphs from lockfiles."
        );
        let stripped = strip_span(src, &doc.span);
        assert!(!stripped.contains("lockfiles"));
        assert!(stripped.contains("def resolve():"));
    }

    #[test]
    fn extracts_ts_jsdoc_and_ignores_license_headers() {
        let lic = "/** Copyright 2026 Example Corp. Licensed under MIT License. */\nexport const x = 1;\n";
        assert!(extract_file_doc("src/a.ts", lic).is_none());

        let doc_src = "/**\n * Middleware that validates bearer tokens on incoming HTTP requests.\n * @module auth\n */\nexport function bearer() {}\n";
        let doc = extract_file_doc("src/auth.ts", doc_src).expect("ts doc");
        assert_eq!(
            doc.query,
            "Middleware that validates bearer tokens on incoming HTTP requests."
        );
        let stripped = strip_span(doc_src, &doc.span);
        assert!(!stripped.contains("bearer tokens"));
        assert!(stripped.contains("export function bearer()"));
    }
}
