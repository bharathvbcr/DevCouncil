//! Tier-2 extraction: recover declarations from a language with no grammar.
//!
//! **The gap this closes.** A file whose language has no linked tree-sitter
//! grammar reached `unavailable_extraction` and contributed *no nodes at all* —
//! not even the `File` node, which is only ever pushed on the tree-sitter path.
//! The file was recorded in `generation_files` and was absent from the graph:
//! invisible to `devmap search`, and unusable as the target of any edge.
//! Measured on two real trees, that silently swallowed every `.proto`
//! (19 files), `.ps1` (17), `.vb`, `.vue` and `.metal` in them.
//!
//! Recovering declarations was only half of that gap; the other half was that
//! the file itself had no node. `unavailable_extraction` now emits the `File`
//! node unconditionally, so a language this scanner cannot help — Markdown,
//! JSON, anything under [`NON_DECLARATIVE_LANGUAGES`] — is still addressable
//! and can still be the target of an edge. This module is responsible for
//! declarations only.
//!
//! **What it does not do.** This is a line scanner, not a parser. It recovers
//! *named top-level declarations* and nothing else: no calls, no imports, no
//! nesting, no types. It cannot know that a match sits inside a string literal
//! or a block comment. So it is deliberately built for **precision over
//! recall** — a missed declaration costs a search hit, while an invented one
//! puts a symbol in the graph that does not exist, and the graph is what other
//! tools reason about.
//!
//! That is also why the result is labelled rather than blended in.
//! [`ExtractionEngine::RegexFallback`] and [`ParseOutcome::Fallback`] mark every
//! file that came through here, so a consumer can tell a parsed symbol from a
//! pattern-matched one. Presenting the two as equivalent would be the same
//! error as an empty `indexed_hash` reading like a computed digest.

use std::sync::OnceLock;

use regex::Regex;

use crate::model::{
    ExtractedCall, ExtractedReference, ExtractedSymbol, ReferenceKind, Span, SymbolKind,
};

/// Maximum non-call references emitted by a lexical Tier-2 reader per file.
pub const MAX_FALLBACK_REFERENCES: usize = 4_000;

/// Maximum call-shaped sites emitted by a lexical Tier-2 reader per file.
pub const MAX_FALLBACK_CALLS: usize = 4_000;

/// Most declarations this can find in one file.
///
/// A bound, not a tuning knob: without it a generated or minified file in an
/// unwired language could contribute tens of thousands of speculative symbols
/// and swamp the graph it is meant to enrich. Exceeding it is reported by
/// [`scan_declarations`] so the truncation is never silent.
pub const MAX_FALLBACK_SYMBOLS: usize = 2_000;

/// Longest line the scanner will consider.
///
/// Minified and generated files have single lines of megabytes; running several
/// regexes across them is unbounded work for a result that is meaningless
/// anyway, since a whole minified bundle on one line has no "declaration at a
/// line" to find.
pub(crate) const MAX_LINE_BYTES: usize = 2_000;

/// A declaration recovered by pattern, with the kind its keyword implies.
struct Pattern {
    regex: Regex,
    kind: SymbolKind,
}

/// The keyword → kind table, compiled once.
///
/// Every pattern anchors at the start of the line (after optional indentation
/// and modifiers) and requires the keyword to be followed by an identifier.
/// Anchoring is what keeps precision high: `function` appearing mid-sentence in
/// a comment or mid-expression in a callback does not match, while
/// `export async function handler(` does.
fn patterns() -> &'static [Pattern] {
    static PATTERNS: OnceLock<Vec<Pattern>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        // Modifiers seen across the languages this tier serves: access
        // keywords, `static`/`final`/`abstract`, `export`/`extern`, `async`,
        // and VB's `Shared`/`Overrides`.
        const MODIFIERS: &str = r"(?:(?:pub(?:\([^)]*\))?|public|private|protected|internal|friend|static|final|abstract|override|overrides|shared|virtual|export|extern|async|const|inline|partial|readonly|unsafe|open|sealed)\s+)*";
        // Unicode-aware, not `[A-Za-z_]`: identifiers are legal in non-Latin
        // scripts across the languages this tier serves, and an ASCII class
        // silently truncates `Café` to `Caf` and misses `Виджет` entirely —
        // producing a *wrong* name rather than no name, which is worse.
        // `-` is included for PowerShell's `Get-Widget` verb-noun convention.
        let identifier = r"([\p{Alphabetic}_][\p{Alphabetic}\p{Nd}_\-]*)";

        let build = |keywords: &str, kind: SymbolKind| Pattern {
            regex: Regex::new(&format!(
                r"(?i)^\s*{MODIFIERS}(?:{keywords})\s+{identifier}"
            ))
            .expect("fallback declaration pattern must compile"),
            kind,
        };

        vec![
            // Callables. `rpc` is protobuf's; `sub`/`proc` are VB/Pascal/Tcl.
            build("fn|func|function|def|defn|defun|sub|proc|procedure|method|rpc", SymbolKind::Function),
            // Namespacing constructs. Kept ahead of the aggregate table and
            // given their own kind because `package llm;` in a `.proto` is a
            // module declaration, not a class, and a consumer filtering the
            // graph by kind would otherwise see one class per protobuf file
            // that does not exist.
            build("module|namespace|package", SymbolKind::Module),
            // Aggregates. `message`/`service` are protobuf, `object`/`actor`
            // Kotlin/Scala/Swift, `record` Java/C#.
            build("class|struct|record|object|actor|message|service", SymbolKind::Class),
            build("interface|protocol|trait", SymbolKind::Interface),
            build("enum", SymbolKind::Enum),
            build("type|typedef|typealias|alias", SymbolKind::Struct),
        ]
    })
}

/// Comment prefixes across the languages this tier serves.
///
/// Line comments only. A declaration inside a `/* … */` block cannot be ruled
/// out without tracking state the scanner deliberately does not keep, which is
/// one of the reasons the result is labelled as pattern-matched.
const COMMENT_PREFIXES: [&str; 7] = ["//", "#", "--", "%", ";", "'", "*"];

fn is_comment(line: &str) -> bool {
    let trimmed = line.trim_start();
    COMMENT_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

/// Whether a recovered name is worth emitting.
///
/// Rejects the keyword-like and punctuation-like captures that anchoring alone
/// lets through — `type = ...`, `class {`, and single letters that are almost
/// always loop variables rather than declarations.
fn is_plausible_name(name: &str) -> bool {
    if name.len() < 2 || name.len() > 128 {
        return false;
    }
    // A name that is itself a declaration keyword means the regex matched a
    // modifier and consumed the wrong token.
    const KEYWORDS: [&str; 24] = [
        "fn",
        "func",
        "function",
        "def",
        "sub",
        "proc",
        "method",
        "rpc",
        "class",
        "struct",
        "record",
        "object",
        "actor",
        "message",
        "service",
        "module",
        "namespace",
        "package",
        "interface",
        "protocol",
        "trait",
        "enum",
        "type",
        "typedef",
    ];
    let lowered = name.to_ascii_lowercase();
    !KEYWORDS.contains(&lowered.as_str())
}

/// Languages where declaration scanning is meaningless or actively wrong.
///
/// Prose and data formats declare nothing, so anything the scanner matches in
/// them is a false positive — and not a harmless one. Run against this
/// workspace before this guard existed, the tier pulled `ReasoningBank`,
/// `TrajectoryOutcome` and `HyDEService` out of *fenced code blocks inside
/// design documents*: Go and TypeScript types that were being described, not
/// defined, attributed as real symbols of a `.md` file. Those enter the graph,
/// join against node ids, and are what other tools then reason about.
///
/// An allowlist would be the wrong shape here. The tier exists precisely to
/// serve languages nobody enumerated, so its default must be "scan"; only the
/// formats known to have no declarations are named.
/// Languages this tier recovers nothing from.
///
/// `html` and `css` were here and are not any more. They were listed because
/// *this file's line scanner* cannot read them, and that was mistaken for the
/// claim that they declare nothing: a stylesheet declares rules, keyframes and
/// custom properties, and a page declares every identity its markup carries.
/// [`crate::markup`] reads both, and [`scan_declarations_in`] dispatches to it,
/// so the list below is once again what its name says — formats with no
/// declarations for any reader to find.
const NON_DECLARATIVE_LANGUAGES: [&str; 7] = [
    "markdown", "json", "yaml", "toml", "config", "text",
    // A notebook's raw form is JSON. Its code lives in escaped string arrays,
    // so a line scan over the raw bytes matches JSON structure and cell
    // metadata, not declarations — the K3 error with a different file
    // extension. `crate::notebook` reconstructs the cells and parses them
    // properly; this keeps the raw form away from the line scanner.
    "notebook",
];

/// Whether tier-2 declaration recovery should run for `language`.
pub fn applies_to(language: &str) -> bool {
    !NON_DECLARATIVE_LANGUAGES.contains(&language)
}

/// The outcome of a fallback scan.
pub struct FallbackScan {
    pub symbols: Vec<ExtractedSymbol>,
    /// Uses this tier could read. Empty for the line scanner, which recovers
    /// declarations only; non-empty for the markup and stylesheet readers, where
    /// a use — a `class` attribute, a `var(--x)` — is as plainly on the page as
    /// the declaration next to it.
    pub references: Vec<ExtractedReference>,
    /// Declarations found beyond [`MAX_FALLBACK_SYMBOLS`] and therefore
    /// dropped. Non-zero means the file's symbol list is a prefix, not a set.
    pub truncated: usize,
    /// Lines skipped for exceeding [`MAX_LINE_BYTES`], and therefore never
    /// pattern-matched at all.
    ///
    /// The symbol cap and the line cap drop declarations for different reasons
    /// and only the first was counted, so the scanner's "N declaration(s)
    /// recovered" was a count of what it kept presented as a count of what is
    /// there. Generated `.proto` and `.ps1` routinely carry lines past this
    /// limit, so this is the ordinary case, not the exotic one.
    pub skipped_long_lines: usize,
    /// Bytes a reader stopped short of, so the total above is a lower bound.
    ///
    /// The markup and stylesheet readers are bounded by bytes as well as by
    /// count — a vendored stylesheet is megabytes of generated rules — and a
    /// byte cap that did not say so would turn "read 2,000 rules of 40,000"
    /// into an answer that looks complete.
    pub unread_bytes: usize,
    /// Call sites the markup or stylesheet reader recognized. Empty for the
    /// line scanner, which recovers declarations only.
    pub calls: Vec<crate::model::ExtractedCall>,
    /// Call sites the reader counted and dropped. Non-zero means [`Self::calls`]
    /// is a prefix, and the fallback reason says so.
    pub truncated_calls: usize,
}

/// Recover top-level declarations from `source` by line pattern.
///
/// Spans are byte offsets into `source` covering the matched declaration line,
/// so `Span::line_range` gives the right line and `devmap search` can show the
/// declaration itself. The span deliberately stops at the end of the line: the
/// scanner does not know where a body ends, and guessing would produce spans
/// that overlap the next declaration.
pub fn scan_declarations(file_path: &str, source: &str) -> FallbackScan {
    scan_declarations_in("generic", file_path, source)
}

/// [`scan_declarations`], told which language it is reading.
///
/// Two of the languages this tier serves are not read by a line scanner at all.
/// A stylesheet's declarations are rules, and a page's are the identities its
/// markup carries; both are structure a line pattern cannot see, which is why
/// `css` and `html` sat in [`NON_DECLARATIVE_LANGUAGES`] claiming to declare
/// nothing. They are read by [`crate::markup`] instead, and dispatched here so
/// that "tier-2 recovery" stays one entry point with two readers behind it
/// rather than a second recovery path bolted on beside the first.
/// Whether this tier reads `language` with a dedicated reader rather than the
/// line scanner.
///
/// The one owner of that list, consulted twice: [`scan_declarations_in`]
/// dispatches on it, and `unavailable_extraction` asks it to decide what the
/// *absence* of declarations means. Those two must agree. When a dedicated
/// reader ran and found nothing, the file genuinely declares nothing — an
/// `.html` page with no ids, a stylesheet with no rules — and that is a complete
/// answer, not a missing grammar. Reporting it as a missing grammar is the K5
/// defect (`devmap-store/tests/kernel_defects_from_source.rs`): 294 of 1,310
/// files counted as parse failures, every one of them prose or data, hiding the
/// 16 real ones.
pub fn has_dedicated_reader(language: &str) -> bool {
    matches!(language, "css" | "html" | "lean")
}

pub fn scan_declarations_in(language: &str, file_path: &str, source: &str) -> FallbackScan {
    match language {
        "lean" => return crate::lean::scan_lean(file_path, source),
        "protobuf" => return scan_protobuf(file_path, source),
        "powershell" => return scan_powershell(file_path, source),
        "css" => {
            return from_markup(
                crate::markup::scan_stylesheet(file_path, source),
                file_path,
                source,
            )
        }
        "html" => {
            let scan = crate::markup::scan_markup_text(file_path, source);
            // A page's inline `<script>` is not parsed here — no grammar is
            // reachable from this tier — but a selector string in it is plain
            // text, and joining it to an anchor the same page declares needs no
            // parser. The gap that remains is the script's *code*, and it is
            // named in that module's documentation rather than left implied.
            let declared = scan.declared_names();
            let budget = crate::markup::MAX_MARKUP_REFERENCES.saturating_sub(scan.references.len());
            let (script_uses, truncated) =
                crate::markup::selector_references(source, &scan.script_regions, &declared, budget);
            let mut scan = scan;
            scan.references.extend(script_uses);
            scan.truncated_references += truncated;
            return from_markup(scan, file_path, source);
        }
        _ => {}
    }
    let mut symbols: Vec<ExtractedSymbol> = Vec::new();
    let mut truncated = 0usize;
    let mut skipped_long_lines = 0usize;
    let mut seen: std::collections::HashSet<(String, usize)> = std::collections::HashSet::new();
    let mut offset = 0usize;

    for line in source.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let trimmed_len = line.trim_end_matches(['\n', '\r']).len();
        if trimmed_len > MAX_LINE_BYTES {
            // Counted, not silent: a declaration on this line is a declaration
            // the file has and the scan does not.
            skipped_long_lines += 1;
            continue;
        }
        if trimmed_len == 0 || is_comment(line) {
            continue;
        }
        let text = &line[..trimmed_len];

        for pattern in patterns() {
            let Some(captures) = pattern.regex.captures(text) else {
                continue;
            };
            let Some(matched) = captures.get(1) else {
                continue;
            };
            let name = matched.as_str();
            if !is_plausible_name(name) {
                continue;
            }
            // One symbol per name per line. Two patterns can match the same
            // line (`public static class Foo` hits both the callable and the
            // aggregate table on some inputs) and the graph must not carry the
            // same declaration twice.
            if !seen.insert((name.to_string(), line_start)) {
                continue;
            }
            if symbols.len() >= MAX_FALLBACK_SYMBOLS {
                truncated += 1;
                continue;
            }
            symbols.push(ExtractedSymbol {
                name: name.to_string(),
                qualified_name: format!("{file_path}::{name}"),
                kind: pattern.kind,
                span: Span {
                    start_byte: line_start,
                    end_byte: line_start + trimmed_len,
                },
                // Exportedness is a language-specific rule this tier cannot
                // evaluate. `false` is the conservative answer: it keeps a
                // pattern-matched symbol out of any consumer that treats
                // "exported" as a public-API claim.
                is_exported: false,
                docstring: None,
                signature: Some(text.trim().to_string()),
                parent_symbol: None,
                body_signature: None,
                declaration_hash: None,
                return_type: None,
            });
            // First matching pattern wins for a given line; the tables are
            // ordered from most to least specific.
            break;
        }
    }

    FallbackScan {
        symbols,
        references: Vec::new(),
        truncated,
        skipped_long_lines,
        unread_bytes: 0,
        calls: Vec::new(),
        truncated_calls: 0,
    }
}

/// Carry a [`crate::markup::MarkupScan`] out through this tier's own result type.
///
/// The two shapes report the same three facts under different names, and this is
/// the one place they are translated, so the caller that builds the `Extraction`
/// needs to know about only one of them.
fn from_markup(scan: crate::markup::MarkupScan, file_path: &str, source: &str) -> FallbackScan {
    let unread_bytes = scan
        .unread
        .iter()
        .map(|range| range.end_byte.saturating_sub(range.start_byte))
        .sum::<usize>()
        .min(source.len());
    let mut references = scan.references;
    // Through the same owner the template path uses. Here every use belongs to
    // the file: a stylesheet's declarations are rules, which are never an edge
    // source, and a page's inline script has no parsed function to belong to
    // because no grammar is reachable from this tier.
    crate::markup::attribute_uses(&mut references, &scan.symbols, file_path);
    FallbackScan {
        symbols: scan.symbols,
        references,
        truncated: scan.truncated_symbols,
        // A line was never the unit here: a stylesheet reader stops at a byte
        // cap, not at a long line, and reporting zero skipped lines for a file
        // it read half of would be true and misleading. `unread_bytes` is the
        // fact, and the reason string says so.
        skipped_long_lines: 0,
        unread_bytes,
        calls: scan.calls,
        truncated_calls: scan.truncated_calls,
    }
}

// ---------------------------------------------------------------------------
// Dedicated lexical Tier-2 reader: Protobuf (`.proto`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtoTokKind {
    Ident,
    Punct,
}

#[derive(Debug, Clone)]
struct ProtoTok<'a> {
    kind: ProtoTokKind,
    text: &'a str,
    start: usize,
    end: usize,
    line_start: usize,
    line_end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtoScopeKind {
    Service,
    Message,
    Enum,
    Other,
}

fn is_protobuf_scalar(name: &str) -> bool {
    matches!(
        name,
        "double"
            | "float"
            | "int32"
            | "int64"
            | "uint32"
            | "uint64"
            | "sint32"
            | "sint64"
            | "fixed32"
            | "fixed64"
            | "sfixed32"
            | "sfixed64"
            | "bool"
            | "string"
            | "bytes"
    )
}

fn is_protobuf_statement_keyword(name: &str) -> bool {
    matches!(
        name,
        "syntax"
            | "edition"
            | "package"
            | "import"
            | "option"
            | "message"
            | "service"
            | "enum"
            | "rpc"
            | "returns"
            | "stream"
            | "oneof"
            | "map"
            | "reserved"
            | "extensions"
            | "extend"
            | "repeated"
            | "optional"
            | "required"
            | "public"
            | "weak"
            | "to"
            | "max"
            | "true"
            | "false"
    )
}

fn tokenize_protobuf(source: &str) -> (Vec<ProtoTok<'_>>, usize) {
    let mut tokens = Vec::new();
    let mut skipped_long_lines = 0usize;
    let mut in_block_comment = false;
    let mut offset = 0usize;

    for line in source.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let trimmed_len = line.trim_end_matches(['\n', '\r']).len();
        if trimmed_len > MAX_LINE_BYTES {
            skipped_long_lines += 1;
            continue;
        }
        let line_end = line_start + trimmed_len;
        let text = &line[..trimmed_len];
        let bytes = text.as_bytes();
        let mut i = 0usize;

        while i < bytes.len() {
            if in_block_comment {
                if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if bytes[i].is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                break;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
            if bytes[i] == b'"' || bytes[i] == b'\'' {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            if matches!(
                bytes[i],
                b'{' | b'}' | b'(' | b')' | b'<' | b'>' | b',' | b';' | b'='
            ) {
                tokens.push(ProtoTok {
                    kind: ProtoTokKind::Punct,
                    text: &text[i..i + 1],
                    start: line_start + i,
                    end: line_start + i + 1,
                    line_start,
                    line_end,
                });
                i += 1;
                continue;
            }
            let ch = text[i..].chars().next().unwrap();
            if ch.is_alphabetic() || ch == '_' || ch == '.' {
                let start = i;
                i += ch.len_utf8();
                while i < text.len() {
                    let next = text[i..].chars().next().unwrap();
                    if next.is_alphanumeric() || next == '_' || next == '.' {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
                let slice = &text[start..i];
                if slice.chars().any(|c| c.is_alphabetic() || c == '_') {
                    tokens.push(ProtoTok {
                        kind: ProtoTokKind::Ident,
                        text: slice,
                        start: line_start + start,
                        end: line_start + i,
                        line_start,
                        line_end,
                    });
                }
                continue;
            }
            i += ch.len_utf8();
        }
    }

    (tokens, skipped_long_lines)
}

fn push_proto_type_ref(
    tok: &ProtoTok<'_>,
    enclosing_symbol: &Option<String>,
    references: &mut Vec<ExtractedReference>,
) {
    let cleaned = tok.text.trim_matches('.');
    if cleaned.is_empty() || is_protobuf_scalar(cleaned) || is_protobuf_statement_keyword(cleaned) {
        return;
    }
    let (receiver_expr, leaf) = match cleaned.rsplit_once('.') {
        Some((pkg, ty)) if !ty.is_empty() => (Some(pkg.to_string()), ty.to_string()),
        _ => (None, cleaned.to_string()),
    };
    if is_protobuf_scalar(&leaf) || leaf.len() < 2 {
        return;
    }
    if references.len() < MAX_FALLBACK_REFERENCES {
        references.push(ExtractedReference {
            name: leaf,
            kind: ReferenceKind::Type,
            span: Span {
                start_byte: tok.start,
                end_byte: tok.end,
            },
            enclosing_symbol: enclosing_symbol.clone(),
            assigned_to: None,
            receiver_expr,
        });
    }
}

fn scan_protobuf(file_path: &str, source: &str) -> FallbackScan {
    let (tokens, skipped_long_lines) = tokenize_protobuf(source);
    let mut symbols: Vec<ExtractedSymbol> = Vec::new();
    let mut references: Vec<ExtractedReference> = Vec::new();
    let mut calls: Vec<ExtractedCall> = Vec::new();
    let mut truncated = 0usize;
    let mut truncated_calls = 0usize;

    let mut brace_depth = 0usize;
    let mut scope_stack: Vec<(usize, Option<String>, ProtoScopeKind)> = Vec::new();
    let mut pending_scope: Option<(Option<String>, ProtoScopeKind)> = None;

    let current_enclosing = |stack: &[(usize, Option<String>, ProtoScopeKind)]| -> Option<String> {
        stack.iter().rev().find_map(|(_, sym, _)| sym.clone())
    };
    let current_kind = |stack: &[(usize, Option<String>, ProtoScopeKind)]| -> ProtoScopeKind {
        stack
            .last()
            .map(|(_, _, kind)| *kind)
            .unwrap_or(ProtoScopeKind::Other)
    };

    let emit_symbol = |name: &str,
                       kind: SymbolKind,
                       line_start: usize,
                       line_end: usize,
                       symbols: &mut Vec<ExtractedSymbol>,
                       truncated: &mut usize|
     -> Option<String> {
        if !is_plausible_name(name) {
            return None;
        }
        let qualified = format!("{file_path}::{name}");
        if symbols.len() >= MAX_FALLBACK_SYMBOLS {
            *truncated += 1;
            return None;
        }
        let sig = source
            .get(line_start..line_end)
            .map(|s| s.trim().to_string());
        symbols.push(ExtractedSymbol {
            name: name.to_string(),
            qualified_name: qualified.clone(),
            kind,
            span: Span {
                start_byte: line_start,
                end_byte: line_end,
            },
            is_exported: false,
            docstring: None,
            signature: sig,
            parent_symbol: None,
            body_signature: None,
            declaration_hash: None,
            return_type: None,
        });
        Some(qualified)
    };

    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = &tokens[idx];

        if tok.kind == ProtoTokKind::Punct && tok.text == "{" {
            brace_depth += 1;
            if let Some((sym, kind)) = pending_scope.take() {
                scope_stack.push((brace_depth, sym, kind));
            }
            idx += 1;
            continue;
        }
        if tok.kind == ProtoTokKind::Punct && tok.text == "}" {
            while scope_stack
                .last()
                .is_some_and(|(depth, _, _)| *depth == brace_depth)
            {
                scope_stack.pop();
            }
            brace_depth = brace_depth.saturating_sub(1);
            pending_scope = None;
            idx += 1;
            continue;
        }

        if tok.kind == ProtoTokKind::Ident {
            match tok.text {
                "package" => {
                    if let Some(name_tok) = tokens
                        .get(idx + 1)
                        .filter(|t| t.kind == ProtoTokKind::Ident)
                    {
                        let _ = emit_symbol(
                            name_tok.text.trim_matches('.'),
                            SymbolKind::Module,
                            tok.line_start,
                            tok.line_end,
                            &mut symbols,
                            &mut truncated,
                        );
                        idx += 2;
                        continue;
                    }
                }
                "message" => {
                    if let Some(name_tok) = tokens
                        .get(idx + 1)
                        .filter(|t| t.kind == ProtoTokKind::Ident)
                    {
                        let qname = emit_symbol(
                            name_tok.text,
                            SymbolKind::Class,
                            tok.line_start,
                            tok.line_end,
                            &mut symbols,
                            &mut truncated,
                        );
                        pending_scope = Some((qname, ProtoScopeKind::Message));
                        idx += 2;
                        continue;
                    }
                }
                "service" => {
                    if let Some(name_tok) = tokens
                        .get(idx + 1)
                        .filter(|t| t.kind == ProtoTokKind::Ident)
                    {
                        let qname = emit_symbol(
                            name_tok.text,
                            SymbolKind::Class,
                            tok.line_start,
                            tok.line_end,
                            &mut symbols,
                            &mut truncated,
                        );
                        pending_scope = Some((qname, ProtoScopeKind::Service));
                        idx += 2;
                        continue;
                    }
                }
                "enum" => {
                    if let Some(name_tok) = tokens
                        .get(idx + 1)
                        .filter(|t| t.kind == ProtoTokKind::Ident)
                    {
                        let qname = emit_symbol(
                            name_tok.text,
                            SymbolKind::Enum,
                            tok.line_start,
                            tok.line_end,
                            &mut symbols,
                            &mut truncated,
                        );
                        pending_scope = Some((qname, ProtoScopeKind::Enum));
                        idx += 2;
                        continue;
                    }
                }
                "rpc" => {
                    if let Some(name_tok) = tokens
                        .get(idx + 1)
                        .filter(|t| t.kind == ProtoTokKind::Ident)
                    {
                        let service_scope = current_enclosing(&scope_stack);
                        let rpc_qname = emit_symbol(
                            name_tok.text,
                            SymbolKind::Function,
                            tok.line_start,
                            tok.line_end,
                            &mut symbols,
                            &mut truncated,
                        );
                        if calls.len() < MAX_FALLBACK_CALLS {
                            calls.push(ExtractedCall {
                                caller_symbol: service_scope.clone(),
                                callee_name: name_tok.text.to_string(),
                                receiver_expr: None,
                                span: Span {
                                    start_byte: name_tok.start,
                                    end_byte: name_tok.end,
                                },
                            });
                        } else {
                            truncated_calls += 1;
                        }
                        let ref_enclosing = rpc_qname.or(service_scope);
                        // Parse `( [stream] ReqType ) returns ( [stream] RespType )`
                        let mut scan = idx + 2;
                        if tokens.get(scan).is_some_and(|t| t.text == "(") {
                            scan += 1;
                            if tokens.get(scan).is_some_and(|t| t.text == "stream") {
                                scan += 1;
                            }
                            if let Some(req_tok) =
                                tokens.get(scan).filter(|t| t.kind == ProtoTokKind::Ident)
                            {
                                push_proto_type_ref(req_tok, &ref_enclosing, &mut references);
                                scan += 1;
                            }
                            if tokens.get(scan).is_some_and(|t| t.text == ")") {
                                scan += 1;
                            }
                        }
                        if tokens.get(scan).is_some_and(|t| t.text == "returns") {
                            scan += 1;
                            if tokens.get(scan).is_some_and(|t| t.text == "(") {
                                scan += 1;
                                if tokens.get(scan).is_some_and(|t| t.text == "stream") {
                                    scan += 1;
                                }
                                if let Some(resp_tok) =
                                    tokens.get(scan).filter(|t| t.kind == ProtoTokKind::Ident)
                                {
                                    push_proto_type_ref(resp_tok, &ref_enclosing, &mut references);
                                    scan += 1;
                                }
                                if tokens.get(scan).is_some_and(|t| t.text == ")") {
                                    scan += 1;
                                }
                            }
                        }
                        idx = scan;
                        continue;
                    }
                }
                "map" if current_kind(&scope_stack) == ProtoScopeKind::Message => {
                    let enclosing = current_enclosing(&scope_stack);
                    if tokens.get(idx + 1).is_some_and(|t| t.text == "<") {
                        let mut scan = idx + 2;
                        while scan < tokens.len() && tokens[scan].text != ">" {
                            if tokens[scan].kind == ProtoTokKind::Ident {
                                push_proto_type_ref(&tokens[scan], &enclosing, &mut references);
                            }
                            scan += 1;
                        }
                        idx = (scan + 1).min(tokens.len());
                        continue;
                    }
                }
                _ if current_kind(&scope_stack) == ProtoScopeKind::Message => {
                    // Message field: `[repeated|optional|required] TypeName field_name = N;`
                    let type_idx = if matches!(tok.text, "repeated" | "optional" | "required") {
                        idx + 1
                    } else {
                        idx
                    };
                    if let (Some(type_tok), Some(field_tok), Some(eq_tok)) = (
                        tokens.get(type_idx),
                        tokens.get(type_idx + 1),
                        tokens.get(type_idx + 2),
                    ) {
                        if type_tok.kind == ProtoTokKind::Ident
                            && field_tok.kind == ProtoTokKind::Ident
                            && eq_tok.text == "="
                            && !is_protobuf_statement_keyword(type_tok.text)
                        {
                            let enclosing = current_enclosing(&scope_stack);
                            push_proto_type_ref(type_tok, &enclosing, &mut references);
                            idx = type_idx + 3;
                            continue;
                        }
                    }
                }
                _ => {}
            }
        }

        idx += 1;
    }

    FallbackScan {
        symbols,
        references,
        truncated,
        skipped_long_lines,
        unread_bytes: 0,
        calls,
        truncated_calls,
    }
}

// ---------------------------------------------------------------------------
// Dedicated lexical Tier-2 reader: PowerShell (`.ps1`, `.psm1`, `.psd1`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PsTokKind {
    Ident,
    Var,
    TypeBracket,
    Punct,
}

#[derive(Debug, Clone)]
struct PsTok<'a> {
    kind: PsTokKind,
    text: &'a str,
    start: usize,
    end: usize,
    line_start: usize,
    line_end: usize,
    line_first: bool,
}

fn is_powershell_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "if" | "else"
            | "elseif"
            | "switch"
            | "for"
            | "foreach"
            | "while"
            | "do"
            | "until"
            | "try"
            | "catch"
            | "finally"
            | "return"
            | "throw"
            | "break"
            | "continue"
            | "param"
            | "begin"
            | "process"
            | "end"
            | "function"
            | "filter"
            | "workflow"
            | "class"
            | "enum"
            | "using"
            | "exit"
            | "trap"
            | "data"
            | "in"
            | "hidden"
            | "static"
            | "dynamicparam"
            | "true"
            | "false"
            | "null"
    )
}

fn is_powershell_scalar_type(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "string"
            | "int"
            | "int32"
            | "int64"
            | "uint32"
            | "uint64"
            | "long"
            | "short"
            | "byte"
            | "sbyte"
            | "char"
            | "bool"
            | "boolean"
            | "void"
            | "object"
            | "double"
            | "float"
            | "single"
            | "decimal"
            | "array"
            | "hashtable"
            | "psobject"
            | "pscustomobject"
            | "scriptblock"
            | "switch"
            | "switchparameter"
            | "regex"
            | "datetime"
            | "timespan"
            | "guid"
            | "uri"
            | "xml"
            | "type"
            | "ref"
    )
}

fn tokenize_powershell(source: &str) -> (Vec<PsTok<'_>>, usize) {
    let mut tokens = Vec::new();
    let mut skipped_long_lines = 0usize;
    let mut in_block_comment = false;
    let mut in_here_string: Option<u8> = None; // b'"' or b'\''
    let mut offset = 0usize;

    for line in source.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let trimmed_len = line.trim_end_matches(['\n', '\r']).len();
        if trimmed_len > MAX_LINE_BYTES {
            skipped_long_lines += 1;
            continue;
        }
        let line_end = line_start + trimmed_len;
        let text = &line[..trimmed_len];
        let bytes = text.as_bytes();

        if let Some(quote) = in_here_string {
            if bytes.len() >= 2 && bytes[0] == quote && bytes[1] == b'@' {
                in_here_string = None;
            }
            continue;
        }

        let mut i = 0usize;
        let mut line_has_token = false;

        while i < bytes.len() {
            if in_block_comment {
                if i + 1 < bytes.len() && bytes[i] == b'#' && bytes[i + 1] == b'>' {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if bytes[i].is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'<' && bytes[i + 1] == b'#' {
                in_block_comment = true;
                i += 2;
                continue;
            }
            if bytes[i] == b'#' {
                break;
            }
            // Here-strings `@"` or `@'` at end of line
            if i + 1 < bytes.len()
                && bytes[i] == b'@'
                && (bytes[i + 1] == b'"' || bytes[i + 1] == b'\'')
                && text[i + 2..].trim().is_empty()
            {
                in_here_string = Some(bytes[i + 1]);
                break;
            }
            // Quoted string literals
            if bytes[i] == b'"' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'`' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                line_has_token = true;
                continue;
            }
            if bytes[i] == b'\'' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                line_has_token = true;
                continue;
            }
            // Static member operator `::`
            if i + 1 < bytes.len() && bytes[i] == b':' && bytes[i + 1] == b':' {
                tokens.push(PsTok {
                    kind: PsTokKind::Punct,
                    text: &text[i..i + 2],
                    start: line_start + i,
                    end: line_start + i + 2,
                    line_start,
                    line_end,
                    line_first: !line_has_token,
                });
                line_has_token = true;
                i += 2;
                continue;
            }
            // Type literal `[TypeName]` or `[System.IO.FileInfo]` or `[Widget[]]`
            if bytes[i] == b'[' {
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && bytes[j] != b']' {
                    if bytes[j] == b'[' && j + 1 < bytes.len() && bytes[j + 1] == b']' {
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                if j < bytes.len() && bytes[j] == b']' && j > start {
                    let inner = &text[start..j];
                    let looks_like_type = inner
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '[' | ']'))
                        && inner
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_alphabetic() || c == '_');
                    if looks_like_type {
                        tokens.push(PsTok {
                            kind: PsTokKind::TypeBracket,
                            text: inner,
                            start: line_start + start,
                            end: line_start + j,
                            line_start,
                            line_end,
                            line_first: !line_has_token,
                        });
                        line_has_token = true;
                        i = j + 1;
                        continue;
                    }
                }
            }
            // Variable `$Name`
            if bytes[i] == b'$' {
                let start = i;
                i += 1;
                while i < text.len() {
                    let next = text[i..].chars().next().unwrap();
                    if next.is_alphanumeric() || next == '_' || next == ':' {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
                tokens.push(PsTok {
                    kind: PsTokKind::Var,
                    text: &text[start..i],
                    start: line_start + start,
                    end: line_start + i,
                    line_start,
                    line_end,
                    line_first: !line_has_token,
                });
                line_has_token = true;
                continue;
            }
            // Named parameter `-Name` (skip as non-ident punctuation/arg so it isn't mistaken for a command)
            if bytes[i] == b'-' {
                i += 1;
                while i < text.len() {
                    let next = text[i..].chars().next().unwrap();
                    if next.is_alphanumeric() || next == '_' {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
                line_has_token = true;
                continue;
            }
            if matches!(
                bytes[i],
                b'{' | b'}' | b'(' | b')' | b';' | b'|' | b'.' | b'=' | b'&' | b',' | b':'
            ) {
                tokens.push(PsTok {
                    kind: PsTokKind::Punct,
                    text: &text[i..i + 1],
                    start: line_start + i,
                    end: line_start + i + 1,
                    line_start,
                    line_end,
                    line_first: !line_has_token,
                });
                line_has_token = true;
                i += 1;
                continue;
            }
            let ch = text[i..].chars().next().unwrap();
            if ch.is_alphabetic() || ch == '_' {
                let start = i;
                i += ch.len_utf8();
                while i < text.len() {
                    let next = text[i..].chars().next().unwrap();
                    if next.is_alphanumeric() || next == '_' || next == '-' || next == ':' {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
                tokens.push(PsTok {
                    kind: PsTokKind::Ident,
                    text: &text[start..i],
                    start: line_start + start,
                    end: line_start + i,
                    line_start,
                    line_end,
                    line_first: !line_has_token,
                });
                line_has_token = true;
                continue;
            }
            i += ch.len_utf8();
            line_has_token = true;
        }
    }

    (tokens, skipped_long_lines)
}

fn push_ps_type_ref(
    tok: &PsTok<'_>,
    enclosing_symbol: &Option<String>,
    references: &mut Vec<ExtractedReference>,
) -> Option<String> {
    let base = tok.text.trim_end_matches("[]");
    if base.is_empty() {
        return None;
    }
    let (receiver_expr, leaf) = match base.rsplit_once('.') {
        Some((ns, ty)) if !ty.is_empty() => (Some(ns.to_string()), ty.to_string()),
        _ => (None, base.to_string()),
    };
    if is_powershell_scalar_type(&leaf) || leaf.len() < 2 {
        return Some(leaf);
    }
    if references.len() < MAX_FALLBACK_REFERENCES {
        references.push(ExtractedReference {
            name: leaf.clone(),
            kind: ReferenceKind::Type,
            span: Span {
                start_byte: tok.start,
                end_byte: tok.end,
            },
            enclosing_symbol: enclosing_symbol.clone(),
            assigned_to: None,
            receiver_expr,
        });
    }
    Some(leaf)
}

fn scan_powershell(file_path: &str, source: &str) -> FallbackScan {
    let (tokens, skipped_long_lines) = tokenize_powershell(source);
    let mut symbols: Vec<ExtractedSymbol> = Vec::new();
    let mut references: Vec<ExtractedReference> = Vec::new();
    let mut calls: Vec<ExtractedCall> = Vec::new();
    let mut truncated = 0usize;
    let mut truncated_calls = 0usize;

    let mut brace_depth = 0usize;
    let mut scope_stack: Vec<(usize, Option<String>)> = Vec::new();
    let mut pending_scope: Option<Option<String>> = None;

    let current_enclosing = |stack: &[(usize, Option<String>)]| -> Option<String> {
        stack.iter().rev().find_map(|(_, sym)| sym.clone())
    };

    let emit_symbol = |raw_name: &str,
                       kind: SymbolKind,
                       line_start: usize,
                       line_end: usize,
                       symbols: &mut Vec<ExtractedSymbol>,
                       truncated: &mut usize|
     -> Option<String> {
        // Strip optional PowerShell scope prefix (`global:Get-Widget` -> `Get-Widget`).
        let name = raw_name.rsplit(':').next().unwrap_or(raw_name);
        if !is_plausible_name(name) {
            return None;
        }
        let qualified = format!("{file_path}::{name}");
        if symbols.len() >= MAX_FALLBACK_SYMBOLS {
            *truncated += 1;
            return None;
        }
        let sig = source
            .get(line_start..line_end)
            .map(|s| s.trim().to_string());
        symbols.push(ExtractedSymbol {
            name: name.to_string(),
            qualified_name: qualified.clone(),
            kind,
            span: Span {
                start_byte: line_start,
                end_byte: line_end,
            },
            is_exported: false,
            docstring: None,
            signature: sig,
            parent_symbol: None,
            body_signature: None,
            declaration_hash: None,
            return_type: None,
        });
        Some(qualified)
    };

    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = &tokens[idx];

        if tok.kind == PsTokKind::Punct && tok.text == "{" {
            brace_depth += 1;
            if let Some(sym) = pending_scope.take() {
                scope_stack.push((brace_depth, sym));
            }
            idx += 1;
            continue;
        }
        if tok.kind == PsTokKind::Punct && tok.text == "}" {
            while scope_stack
                .last()
                .is_some_and(|(depth, _)| *depth == brace_depth)
            {
                scope_stack.pop();
            }
            brace_depth = brace_depth.saturating_sub(1);
            pending_scope = None;
            idx += 1;
            continue;
        }

        // Type literal `[Widget]` and optional static call `[Widget]::Create(...)`
        if tok.kind == PsTokKind::TypeBracket {
            let enclosing = current_enclosing(&scope_stack);
            let leaf = push_ps_type_ref(tok, &enclosing, &mut references);
            if tokens.get(idx + 1).is_some_and(|t| t.text == "::")
                && tokens
                    .get(idx + 2)
                    .is_some_and(|t| t.kind == PsTokKind::Ident)
                && tokens.get(idx + 3).is_some_and(|t| t.text == "(")
            {
                let method = &tokens[idx + 2];
                if calls.len() < MAX_FALLBACK_CALLS {
                    calls.push(ExtractedCall {
                        caller_symbol: enclosing,
                        callee_name: method.text.to_string(),
                        receiver_expr: leaf,
                        span: Span {
                            start_byte: method.start,
                            end_byte: method.end,
                        },
                    });
                } else {
                    truncated_calls += 1;
                }
                idx += 3;
                continue;
            }
            idx += 1;
            continue;
        }

        // Instance method call `$obj.Method(...)`
        if tok.kind == PsTokKind::Var
            && tokens.get(idx + 1).is_some_and(|t| t.text == ".")
            && tokens
                .get(idx + 2)
                .is_some_and(|t| t.kind == PsTokKind::Ident)
            && tokens.get(idx + 3).is_some_and(|t| t.text == "(")
        {
            let method = &tokens[idx + 2];
            let receiver = tok.text.trim_start_matches('$');
            let enclosing = current_enclosing(&scope_stack);
            if calls.len() < MAX_FALLBACK_CALLS {
                calls.push(ExtractedCall {
                    caller_symbol: enclosing,
                    callee_name: method.text.to_string(),
                    receiver_expr: (!receiver.is_empty()).then(|| receiver.to_string()),
                    span: Span {
                        start_byte: method.start,
                        end_byte: method.end,
                    },
                });
            } else {
                truncated_calls += 1;
            }
            idx += 3;
            continue;
        }

        if tok.kind == PsTokKind::Ident {
            let lowered = tok.text.to_ascii_lowercase();
            match lowered.as_str() {
                "function" | "filter" | "workflow" => {
                    if let Some(name_tok) =
                        tokens.get(idx + 1).filter(|t| t.kind == PsTokKind::Ident)
                    {
                        let qname = emit_symbol(
                            name_tok.text,
                            SymbolKind::Function,
                            tok.line_start,
                            tok.line_end,
                            &mut symbols,
                            &mut truncated,
                        );
                        pending_scope = Some(qname);
                        idx += 2;
                        continue;
                    }
                }
                "class" => {
                    if let Some(name_tok) =
                        tokens.get(idx + 1).filter(|t| t.kind == PsTokKind::Ident)
                    {
                        let qname = emit_symbol(
                            name_tok.text,
                            SymbolKind::Class,
                            tok.line_start,
                            tok.line_end,
                            &mut symbols,
                            &mut truncated,
                        );
                        pending_scope = Some(qname);
                        idx += 2;
                        continue;
                    }
                }
                "enum" => {
                    if let Some(name_tok) =
                        tokens.get(idx + 1).filter(|t| t.kind == PsTokKind::Ident)
                    {
                        let qname = emit_symbol(
                            name_tok.text,
                            SymbolKind::Enum,
                            tok.line_start,
                            tok.line_end,
                            &mut symbols,
                            &mut truncated,
                        );
                        pending_scope = Some(qname);
                        idx += 2;
                        continue;
                    }
                }
                _ => {
                    let at_command_head = tok.line_first
                        || idx > 0
                            && tokens[idx - 1].kind == PsTokKind::Punct
                            && matches!(tokens[idx - 1].text, ";" | "|" | "{" | "(" | "=" | "&");
                    let followed_by_assignment = tokens
                        .get(idx + 1)
                        .is_some_and(|next| matches!(next.text, "=" | ":"));
                    if at_command_head
                        && !followed_by_assignment
                        && !is_powershell_keyword(tok.text)
                        && tok.text.len() >= 2
                    {
                        let callee = tok.text.rsplit(':').next().unwrap_or(tok.text);
                        if callee.len() >= 2 && !is_powershell_keyword(callee) {
                            let enclosing = current_enclosing(&scope_stack);
                            if calls.len() < MAX_FALLBACK_CALLS {
                                calls.push(ExtractedCall {
                                    caller_symbol: enclosing,
                                    callee_name: callee.to_string(),
                                    receiver_expr: None,
                                    span: Span {
                                        start_byte: tok.start,
                                        end_byte: tok.end,
                                    },
                                });
                            } else {
                                truncated_calls += 1;
                            }
                        }
                    }
                }
            }
        }

        idx += 1;
    }

    FallbackScan {
        symbols,
        references,
        truncated,
        skipped_long_lines,
        unread_bytes: 0,
        calls,
        truncated_calls,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(source: &str) -> Vec<String> {
        scan_declarations("f.txt", source)
            .symbols
            .into_iter()
            .map(|symbol| symbol.name)
            .collect()
    }

    /// `package` is a module, not a class.
    ///
    /// Every `.proto` file opens with one, so mapping it to `Class` put a
    /// non-existent class in the graph for each protobuf file in the tree.
    #[test]
    fn namespacing_keywords_are_modules_not_classes() {
        let scan = scan_declarations("api.proto", "package llm;\nmessage Req {\n");
        let package = scan.symbols.iter().find(|s| s.name == "llm").unwrap();
        assert_eq!(package.kind, SymbolKind::Module);
        let message = scan.symbols.iter().find(|s| s.name == "Req").unwrap();
        assert_eq!(message.kind, SymbolKind::Class);
    }

    #[test]
    fn recovers_protobuf_messages_services_and_rpcs() {
        let source = "syntax = \"proto3\";\n\
                      package api.v1;\n\
                      \n\
                      message GetUserRequest {\n  string id = 1;\n}\n\
                      service UserService {\n  rpc GetUser(GetUserRequest) returns (User);\n}\n";
        let found = names(source);
        assert!(found.contains(&"GetUserRequest".to_string()), "{found:?}");
        assert!(found.contains(&"UserService".to_string()), "{found:?}");
        assert!(found.contains(&"GetUser".to_string()), "{found:?}");
    }

    #[test]
    fn recovers_powershell_and_visual_basic_declarations() {
        let found = names(
            "function Get-Widget {\n  param($Id)\n}\n\
             Public Sub Main()\nEnd Sub\n\
             Public Class Widget\nEnd Class\n",
        );
        assert!(found.contains(&"Get-Widget".to_string()), "{found:?}");
        assert!(found.contains(&"Main".to_string()), "{found:?}");
        assert!(found.contains(&"Widget".to_string()), "{found:?}");
    }

    /// Precision matters more than recall here: an invented symbol enters the
    /// graph that other tools then reason about.
    #[test]
    fn does_not_invent_symbols_from_comments_or_prose() {
        assert!(names("// the function handler was removed\n").is_empty());
        assert!(names("# class Foo used to live here\n").is_empty());
        assert!(names("-- type Bar is gone\n").is_empty());
        // Prose that merely contains a keyword mid-sentence.
        assert!(names("This function is described in the docs.\n").is_empty());
        // A call, not a declaration.
        assert!(names("    handler(function() { return 1; });\n").is_empty());
    }

    #[test]
    fn a_keyword_alone_is_not_a_name() {
        assert!(names("type =\n").is_empty());
        assert!(names("class {\n").is_empty());
        // Single letters are loop variables far more often than declarations.
        assert!(names("def f\n").is_empty());
    }

    #[test]
    fn spans_point_at_the_declaration_line() {
        let source = "header\n\nfunction Widget() {\n";
        let scan = scan_declarations("a.ps1", source);
        assert_eq!(scan.symbols.len(), 1);
        let span = &scan.symbols[0].span;
        assert_eq!(
            &source[span.start_byte..span.end_byte],
            "function Widget() {"
        );
        assert_eq!(span.line_range(source), (3, 3));
    }

    #[test]
    fn qualified_names_are_file_scoped_like_every_other_extractor() {
        let scan = scan_declarations("pkg/api.proto", "message User {\n");
        assert_eq!(scan.symbols[0].qualified_name, "pkg/api.proto::User");
    }

    /// A generated file must not be able to flood the graph.
    #[test]
    fn symbol_count_is_bounded_and_the_truncation_is_reported() {
        let mut source = String::new();
        for index in 0..(MAX_FALLBACK_SYMBOLS + 50) {
            source.push_str(&format!("function Sym{index}()\n"));
        }
        let scan = scan_declarations("big.ps1", &source);
        assert_eq!(scan.symbols.len(), MAX_FALLBACK_SYMBOLS);
        assert_eq!(scan.truncated, 50, "dropped declarations must be counted");
    }

    /// A minified single-line bundle is skipped rather than scanned.
    #[test]
    fn absurdly_long_lines_are_skipped() {
        let long = format!("function A(){}\n", "x".repeat(MAX_LINE_BYTES + 10));
        assert!(scan_declarations("min.js", &long).symbols.is_empty());
    }

    #[test]
    fn empty_and_whitespace_sources_yield_nothing() {
        assert!(scan_declarations("e.txt", "").symbols.is_empty());
        assert!(scan_declarations("w.txt", "\n\n   \n").symbols.is_empty());
    }

    /// Non-ASCII must not panic the byte-offset arithmetic.
    #[test]
    fn multibyte_content_keeps_spans_valid() {
        let source = "// коммент\nfunction Виджет()\nclass Café\n";
        let scan = scan_declarations("u.txt", source);
        for symbol in &scan.symbols {
            // Slicing at these offsets would panic if they were not on
            // character boundaries.
            let _ = &source[symbol.span.start_byte..symbol.span.end_byte];
        }
        assert!(scan.symbols.iter().any(|s| s.name == "Café"));
    }
}

#[cfg(test)]
mod applicability_tests {
    use super::*;

    /// Prose and data formats must never be declaration-scanned.
    ///
    /// This is not a style preference. Before the guard, the tier attributed
    /// `ReasoningBank`, `TrajectoryOutcome` and `HyDEService` — Go and
    /// TypeScript types written inside fenced code blocks in design documents —
    /// to the `.md` files that merely described them, putting symbols in the
    /// graph that do not exist anywhere.
    #[test]
    fn prose_and_data_formats_are_not_scanned() {
        for language in [
            "markdown", "json", "yaml", "toml", "config", "text", "notebook",
        ] {
            assert!(
                !applies_to(language),
                "{language} declares nothing; scanning it can only invent symbols"
            );
        }
    }

    /// `html` and `css` are served by this tier, and **not** by its line scanner.
    ///
    /// They used to be in the list above, which read as "these declare nothing".
    /// That was never true of them — a stylesheet declares rules, keyframes and
    /// custom properties, and a page declares every identity its markup carries —
    /// it was true of *the line scanner*, which cannot see any of that. They are
    /// dispatched to [`crate::markup`] before the line scanner runs.
    ///
    /// The second half of this test is the one that has to keep holding. The
    /// reason those two sat with the prose formats is that the line scanner is
    /// actively wrong on them: a page or a stylesheet containing the word
    /// `function` or `class` at the start of a line would have declarations
    /// attributed to it that do not exist, which is the `ReasoningBank` failure
    /// above with a different extension. So the dispatch is asserted to *replace*
    /// the line scan, not to precede it.
    #[test]
    fn markup_and_stylesheets_are_read_by_their_own_reader_not_the_line_scanner() {
        for language in ["html", "css"] {
            assert!(
                applies_to(language),
                "{language} has declarations, and a reader for them"
            );
        }

        // Text that the line scanner matches and neither real reader should.
        let trap = "<p>\nfunction ghostFunction() {}\nclass GhostClass {}\n</p>\n";
        let names: Vec<String> = scan_declarations_in("html", "page.html", trap)
            .symbols
            .iter()
            .map(|symbol| symbol.name.clone())
            .collect();
        assert!(
            !names.contains(&"ghostFunction".to_string())
                && !names.contains(&"GhostClass".to_string()),
            "the line scanner ran over a page and invented declarations: {names:?}"
        );

        let css_trap = "/* function ghostFunction() {} */\n.real { color: red; }\n";
        let names: Vec<String> = scan_declarations_in("css", "app.css", css_trap)
            .symbols
            .iter()
            .map(|symbol| symbol.name.clone())
            .collect();
        assert_eq!(
            names,
            vec![".real".to_string()],
            "a stylesheet yields its rules and nothing the line scanner would have matched"
        );
    }

    /// The default is to scan, because the tier exists for languages nobody
    /// enumerated. A new unwired language must be served without a code change.
    #[test]
    fn unknown_and_programming_languages_are_scanned() {
        for language in [
            "protobuf",
            "powershell",
            "vb",
            "generic",
            "some-future-lang",
        ] {
            assert!(
                applies_to(language),
                "{language} should get tier-2 recovery"
            );
        }
    }

    /// A markdown code fence is exactly the shape that produced the false
    /// positives, so it is pinned as a scanner-level fact too: the guard above
    /// is what prevents it, and this documents what it prevents.
    #[test]
    fn a_fenced_code_block_would_otherwise_yield_symbols() {
        let doc = "# Design\n\nWe will add:\n\n```go\ntype ReasoningBank struct {\n}\n```\n";
        let scanned = scan_declarations("plan.md", doc);
        assert!(
            !scanned.symbols.is_empty(),
            "precondition: the raw scanner does match inside fences"
        );
        assert!(
            !applies_to("markdown"),
            "so markdown must be excluded before it ever reaches the scanner"
        );
    }

    #[test]
    fn protobuf_reader_emits_rpc_calls_and_type_refs_while_skipping_comments_strings_and_long_lines(
    ) {
        let long_line = format!(
            "message SkippedMessage {{ {} }}\n",
            "x".repeat(MAX_LINE_BYTES + 20)
        );
        let source = format!(
            "syntax = \"proto3\";\n\
             package api.v1;\n\
             // rpc FakeCommentRpc(GhostReq) returns (GhostResp);\n\
             /*\n\
              * message FakeBlockComment {{\n\
              *   GhostField f = 1;\n\
              * }}\n\
              */\n\
             {long_line}\
             message GetUserRequest {{\n\
               string id = 1;\n\
               repeated common.Tag tags = 2;\n\
               map<string, Profile> profiles = 3;\n\
               option (note) = \"rpc NotARpc(FakeType) returns (FakeResp);\";\n\
             }}\n\
             service UserService {{\n\
               rpc GetUser(stream GetUserRequest) returns (api.v1.User);\n\
             }}\n"
        );

        let scan = scan_declarations_in("protobuf", "api.proto", &source);
        assert_eq!(scan.skipped_long_lines, 1);

        let symbol_names: Vec<&str> = scan.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(symbol_names.contains(&"api.v1"), "{symbol_names:?}");
        assert!(symbol_names.contains(&"GetUserRequest"), "{symbol_names:?}");
        assert!(symbol_names.contains(&"UserService"), "{symbol_names:?}");
        assert!(symbol_names.contains(&"GetUser"), "{symbol_names:?}");
        assert!(
            !symbol_names.contains(&"FakeCommentRpc"),
            "{symbol_names:?}"
        );
        assert!(
            !symbol_names.contains(&"FakeBlockComment"),
            "{symbol_names:?}"
        );
        assert!(
            !symbol_names.contains(&"SkippedMessage"),
            "{symbol_names:?}"
        );
        assert!(!symbol_names.contains(&"NotARpc"), "{symbol_names:?}");

        assert!(
            scan.calls.iter().any(|c| c.callee_name == "GetUser"
                && c.caller_symbol.as_deref() == Some("api.proto::UserService")),
            "expected RPC call for GetUser: {:?}",
            scan.calls
        );
        assert!(
            !scan
                .calls
                .iter()
                .any(|c| c.callee_name == "FakeCommentRpc" || c.callee_name == "NotARpc"),
            "comments and strings must not produce RPC calls: {:?}",
            scan.calls
        );

        let type_refs: Vec<(&str, Option<&str>)> = scan
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Type)
            .map(|r| (r.name.as_str(), r.receiver_expr.as_deref()))
            .collect();
        assert!(
            type_refs.contains(&("Tag", Some("common"))),
            "{type_refs:?}"
        );
        assert!(type_refs.contains(&("Profile", None)), "{type_refs:?}");
        assert!(
            type_refs.contains(&("GetUserRequest", None)),
            "{type_refs:?}"
        );
        assert!(
            type_refs.contains(&("User", Some("api.v1"))),
            "{type_refs:?}"
        );
        assert!(
            !type_refs.iter().any(|(name, _)| matches!(
                *name,
                "string" | "GhostReq" | "GhostField" | "FakeType"
            )),
            "scalars, comments, and strings must not emit type refs: {type_refs:?}"
        );
    }

    #[test]
    fn powershell_reader_emits_command_calls_and_type_refs_while_skipping_comments_strings_and_long_lines(
    ) {
        let long_line = format!(
            "function Skipped-Func {{ {} }}\n",
            "x".repeat(MAX_LINE_BYTES + 20)
        );
        let source = format!(
            "# Fake-CommentCmd -Arg 1\n\
             <#\n\
             function Ghost-BlockFunc {{ Invoke-Ghost }}\n\
             [GhostType]::Run()\n\
             #>\n\
             {long_line}\
             class Widget {{\n\
               [string]$Name\n\
             }}\n\
             function Get-Widget {{\n\
               param([Widget]$Item, [System.IO.FileInfo]$Path)\n\
               $msg = \"Invoke-StringFake -Name x\"\n\
               $Item.Render()\n\
               [Widget]::Create()\n\
               return $msg\n\
             }}\n\
             function Invoke-Probe {{\n\
               Get-Widget -Name 'x' | Write-Output\n\
             }}\n"
        );

        let scan = scan_declarations_in("powershell", "probe.ps1", &source);
        assert_eq!(scan.skipped_long_lines, 1);

        let symbol_names: Vec<&str> = scan.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(symbol_names.contains(&"Widget"), "{symbol_names:?}");
        assert!(symbol_names.contains(&"Get-Widget"), "{symbol_names:?}");
        assert!(symbol_names.contains(&"Invoke-Probe"), "{symbol_names:?}");
        assert!(
            !symbol_names.contains(&"Ghost-BlockFunc"),
            "{symbol_names:?}"
        );
        assert!(!symbol_names.contains(&"Skipped-Func"), "{symbol_names:?}");

        let callees: Vec<&str> = scan.calls.iter().map(|c| c.callee_name.as_str()).collect();
        assert!(callees.contains(&"Get-Widget"), "{callees:?}");
        assert!(callees.contains(&"Write-Output"), "{callees:?}");
        assert!(callees.contains(&"Render"), "{callees:?}");
        assert!(callees.contains(&"Create"), "{callees:?}");
        assert!(
            !callees.iter().any(|name| matches!(
                *name,
                "Fake-CommentCmd" | "Invoke-Ghost" | "Run" | "Invoke-StringFake" | "return"
            )),
            "comments, strings, and keywords must not emit calls: {callees:?}"
        );

        let type_refs: Vec<(&str, Option<&str>)> = scan
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Type)
            .map(|r| (r.name.as_str(), r.receiver_expr.as_deref()))
            .collect();
        assert!(type_refs.contains(&("Widget", None)), "{type_refs:?}");
        assert!(
            type_refs.contains(&("FileInfo", Some("System.IO"))),
            "{type_refs:?}"
        );
        assert!(
            !type_refs
                .iter()
                .any(|(name, _)| *name == "string" || *name == "GhostType"),
            "scalars and block comments must not emit type refs: {type_refs:?}"
        );
    }
}
