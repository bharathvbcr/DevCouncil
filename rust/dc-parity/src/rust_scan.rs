//! Comment- and `#[cfg(test)]`-aware Rust source scanner for inspecting
//! vendored crate copies and historical git commits (Manvi/Jarvis pins).
//!
//! No regex engine is used: the scanner walks UTF-8 bytes directly, handling
//! line comments, nested block comments, normal/raw strings, char literals, and
//! `#[cfg(test)]` items.

/// Strips line comments, nested block comments, and optionally blanks string
/// literal contents (preserving decimal integer strings right after `=`, e.g.
/// `EXTRACTION_SCHEMA_VERSION: &str = "109"`).
pub fn strip_comments(source: &str, blank_strings: bool) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Line comment
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        // Nested block comment
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let mut depth = 0usize;
            while i < len {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        // Raw string literal r"..." or r#"..."#
        if bytes[i] == b'r'
            && (i == 0 || !is_ident_byte(bytes[i - 1]))
            && let Some((hashes, start_quote)) = raw_string_prefix(bytes, i)
        {
            let mut end = start_quote + 1;
            let mut closed = false;
            while end < len {
                if bytes[end] == b'"' {
                    let mut h = 0;
                    while h < hashes && end + 1 + h < len && bytes[end + 1 + h] == b'#' {
                        h += 1;
                    }
                    if h == hashes {
                        end = end + 1 + hashes;
                        closed = true;
                        break;
                    }
                }
                end += 1;
            }
            if !closed {
                end = len;
            }
            let literal = &source[i..end];
            push_string_literal(&mut out, literal, blank_strings);
            i = end;
            continue;
        }
        // Normal string literal "..."
        if bytes[i] == b'"' {
            let mut end = i + 1;
            while end < len && bytes[end] != b'"' {
                if bytes[end] == b'\\' && end + 1 < len {
                    end += 2;
                } else {
                    end += 1;
                }
            }
            if end < len {
                end += 1;
            }
            let literal = &source[i..end];
            push_string_literal(&mut out, literal, blank_strings);
            i = end;
            continue;
        }
        // Char literal 'x' or '\x' (distinct from lifetimes like 'static)
        if bytes[i] == b'\''
            && let Some(char_end) = char_literal_end(bytes, i)
        {
            out.push_str(&source[i..char_end]);
            i = char_end;
            continue;
        }
        // Regular UTF-8 char
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn raw_string_prefix(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut j = start + 1;
    let mut hashes = 0;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b'"' {
        Some((hashes, j))
    } else {
        None
    }
}

fn char_literal_end(bytes: &[u8], start: usize) -> Option<usize> {
    if start + 2 >= bytes.len() {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let mut j = start + 2;
        while j < bytes.len() && j < start + 12 {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            if bytes[j] == b'\n' {
                return None;
            }
            j += 1;
        }
        None
    } else {
        // Single char followed by closing quote (handle UTF-8 char)
        let s = std::str::from_utf8(&bytes[start + 1..]).ok()?;
        let ch = s.chars().next()?;
        let close = start + 1 + ch.len_utf8();
        if close < bytes.len() && bytes[close] == b'\'' {
            Some(close + 1)
        } else {
            None
        }
    }
}

fn push_string_literal(out: &mut String, literal: &str, blank_strings: bool) {
    if !blank_strings {
        out.push_str(literal);
        return;
    }
    let keep_decimal = literal.starts_with('"')
        && literal.ends_with('"')
        && literal.len() >= 3
        && literal[1..literal.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit())
        && out.trim_end().ends_with('=');

    if keep_decimal {
        out.push_str(literal);
        return;
    }
    if let (Some(open), Some(close)) = (literal.find('"'), literal.rfind('"'))
        && close > open
    {
        out.push_str(&literal[..=open]);
        for ch in literal[open + 1..close].chars() {
            if ch == '\n' {
                out.push('\n');
            } else {
                out.push(' ');
            }
        }
        out.push_str(&literal[close..]);
    } else {
        out.push_str(literal);
    }
}

/// Removes items gated by `#[cfg(test)]` from comment-stripped Rust source.
pub fn strip_cfg_test(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if let Some(after_attr) = match_cfg_test_attr(bytes, i) {
            let mut j = after_attr;
            while j < len && bytes[j] != b'{' && bytes[j] != b';' {
                j += 1;
            }
            if j < len && bytes[j] == b'{' {
                let mut depth = 0usize;
                while j < len {
                    if bytes[j] == b'\''
                        && let Some(char_end) = char_literal_end(bytes, j)
                    {
                        j = char_end;
                        continue;
                    }
                    if bytes[j] == b'{' {
                        depth += 1;
                    } else if bytes[j] == b'}' {
                        depth -= 1;
                        if depth == 0 {
                            j += 1;
                            break;
                        }
                    }
                    j += 1;
                }
            } else if j < len {
                j += 1;
            }
            i = j;
            continue;
        }
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn match_cfg_test_attr(bytes: &[u8], start: usize) -> Option<usize> {
    if start + 12 > bytes.len() || bytes[start] != b'#' || bytes[start + 1] != b'[' {
        return None;
    }
    let mut j = start + 2;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if !bytes[j..].starts_with(b"cfg") {
        return None;
    }
    j += 3;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'(' {
        return None;
    }
    j += 1;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if !bytes[j..].starts_with(b"test") {
        return None;
    }
    j += 4;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b')' {
        return None;
    }
    j += 1;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b']' {
        return None;
    }
    Some(j + 1)
}

/// Extracts a single `pub const NAME: <int | &str> = N;` declaration from Rust
/// source. Returns `None` if missing, malformed, or declared twice with
/// conflicting values.
pub fn extract_rust_constant(source: &str, name: &str) -> Option<i64> {
    extract_rust_constant_with_visibility(source, name, false)
}

/// Extracts a single `pub const NAME: <int | &str> = N;` declaration from Rust
/// source, optionally also matching `pub(crate) const NAME:` when
/// `allow_pub_crate` is true (used for crate-internal schema constants re-exported
/// through a crate root, such as `dc_grep::lexical::ingest::ENCODED_SCHEMA`).
pub fn extract_rust_constant_with_visibility(
    source: &str,
    name: &str,
    allow_pub_crate: bool,
) -> Option<i64> {
    let cleaned = strip_cfg_test(&strip_comments(source, true));
    let mut found: Vec<i64> = Vec::new();
    let needles: Vec<String> = if allow_pub_crate {
        vec![
            format!("pub const {name}:"),
            format!("pub(crate) const {name}:"),
        ]
    } else {
        vec![format!("pub const {name}:")]
    };

    for needle in &needles {
        let mut search_from = 0;

        while let Some(rel) = cleaned[search_from..].find(needle.as_str()) {
            let abs = search_from + rel;
            search_from = abs + needle.len();

            // Ensure `pub` is not glued to an identifier on the left.
            if abs > 0 && is_ident_byte(cleaned.as_bytes()[abs - 1]) {
                continue;
            }

            let after_colon = cleaned[abs + needle.len()..].trim_start();
            let Some(semi_idx) = after_colon.find(';') else {
                continue;
            };
            let decl = after_colon[..semi_idx].trim();
            let Some((ty_part, val_part)) = decl.split_once('=') else {
                continue;
            };
            let ty = ty_part.trim();
            let val = val_part.trim();

            let parsed = if is_rust_int_type(ty) {
                if !val.is_empty() && val.bytes().all(|b| b.is_ascii_digit()) {
                    val.parse::<i64>().ok()
                } else {
                    None
                }
            } else if is_rust_str_type(ty) {
                val.strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|s| s.parse::<i64>().ok())
            } else {
                None
            };

            if let Some(n) = parsed {
                found.push(n);
            }
        }
    }

    let first = *found.first()?;
    if found.iter().all(|&v| v == first) {
        Some(first)
    } else {
        None
    }
}

fn is_rust_int_type(ty: &str) -> bool {
    matches!(
        ty,
        "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize"
    )
}

fn is_rust_str_type(ty: &str) -> bool {
    let Some(rest) = ty.strip_prefix('&') else {
        return false;
    };
    let rest = rest.trim_start();
    if rest == "str" {
        return true;
    }
    if let Some(after_lt) = rest.strip_prefix("'static") {
        return after_lt.starts_with(char::is_whitespace) && after_lt.trim_start() == "str";
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_integer_and_string_constants() {
        assert_eq!(
            extract_rust_constant(
                "pub const CURRENT_SCHEMA_VERSION: i32 = 30;",
                "CURRENT_SCHEMA_VERSION"
            ),
            Some(30)
        );
        assert_eq!(
            extract_rust_constant("pub const WORKBENCH_SCHEMA: i64 = 17;", "WORKBENCH_SCHEMA"),
            Some(17)
        );
        assert_eq!(
            extract_rust_constant(
                "pub const EXTRACTION_SCHEMA_VERSION: &str = \"109\";",
                "EXTRACTION_SCHEMA_VERSION"
            ),
            Some(109)
        );
        assert_eq!(
            extract_rust_constant(
                "pub const EXTRACTION_SCHEMA_VERSION: &'static str = \"9\";",
                "EXTRACTION_SCHEMA_VERSION"
            ),
            Some(9)
        );
    }

    #[test]
    fn ignores_comments_strings_and_cfg_test() {
        let src = r#"
// pub const SCHEMA_VERSION: u32 = 99;
/* nested /* block */ pub const SCHEMA_VERSION: u32 = 98; */
const DOC: &str = "pub const SCHEMA_VERSION: u32 = 97;";
pub const SCHEMA_VERSION: u32 = 11;
#[cfg(test)]
mod tests {
    pub const SCHEMA_VERSION: u32 = 1;
}
"#;
        assert_eq!(extract_rust_constant(src, "SCHEMA_VERSION"), Some(11));
    }

    #[test]
    fn rejects_conflicting_or_non_literal_declarations() {
        let conflict = "#[cfg(a)]\npub const X: u32 = 1;\n#[cfg(not(a))]\npub const X: u32 = 2;";
        assert_eq!(extract_rust_constant(conflict, "X"), None);
        assert_eq!(
            extract_rust_constant("pub const X: u32 = 1 + 1;", "X"),
            None
        );
        assert_eq!(
            extract_rust_constant("pub const X: &str = \"1a\";", "X"),
            None
        );
        assert_eq!(
            extract_rust_constant("pub(crate) const X: u32 = 2;", "X"),
            None
        );
    }
}
