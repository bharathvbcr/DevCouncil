//! Pure-text HTTP client call site scanner shared by indexing (`devmap-store`)
//! and query fallback (`devmap-query`).
//!
//! Ungated: depends only on `regex`, so `--no-default-features` query builds
//! and full builds share the exact same extraction rules.

use std::collections::BTreeSet;

use regex::Regex;

/// Lines of context read after a call site when looking for response keys.
const SCAN_WINDOW: usize = 40;

/// Longest a call's text is followed: lines and bytes. A request's arguments
/// are a few lines; a runaway paren is a minified bundle or a string with an
/// unbalanced bracket in it.
const CALL_TEXT_LINES: usize = 12;
const CALL_TEXT_BYTES: usize = 2_048;

struct SitePatterns {
    fetch_open: Regex,
    fetch_method: Regex,
    verbed: Regex,
    wrapper_open: Regex,
    resp_var: Regex,
    json_var: Regex,
    destructure: Regex,
}

fn patterns() -> &'static SitePatterns {
    static P: std::sync::OnceLock<SitePatterns> = std::sync::OnceLock::new();
    P.get_or_init(|| SitePatterns {
        fetch_open: Regex::new(r"(?i)\bfetch\s*\(").unwrap(),
        fetch_method: Regex::new(r#"(?i)\bmethod\s*:\s*(?:(['"`])(\w+)['"`])?"#).unwrap(),
        wrapper_open: Regex::new(
            r"(?i)\b([\w$]*(?:client|api|http|fetcher|requester|request|ky|got|superagent)[\w$]*)\s*\.\s*(get|post|put|patch|delete)\s*(?:<[^()]*>)?\s*\(",
        )
        .unwrap(),
        verbed: Regex::new(
            r#"(?i)\b(?:axios(?:\.default)?|requests|httpx)\.(get|post|put|patch|delete)\s*\(\s*['"`]([^'"`]+)['"`]"#,
        )
        .unwrap(),
        resp_var: Regex::new(
            r"(?i)(?:const|let|var)\s+(\w+)\s*=\s*(?:await\s+)?(?:fetch|axios|requests|httpx)",
        )
        .unwrap(),
        json_var: Regex::new(r"(?i)(?:const|let|var)\s+(\w+)\s*=\s*(?:await\s+)?(\w+)\.json\s*\(")
            .unwrap(),
        destructure: Regex::new(r"(?i)const\s*\{\s*([^}]+)\s*\}\s*=\s*(?:await\s+)?").unwrap(),
    })
}

/// One indexed HTTP client call site row (or unreadable-shape marker row when
/// `url` is empty and `unreadable_count > 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedRouteSiteRow {
    /// 1-indexed line number in the file.
    pub line: usize,
    /// Matched URL literal (empty for unreadable-only marker rows).
    pub url: String,
    /// HTTP verb (`GET`, `POST`, ..., or `ANY`; empty for unreadable-only rows).
    pub verb: String,
    /// Response variable name inferred from the scan window.
    pub response_var: String,
    /// Sorted list of response property keys accessed in the scan window.
    pub accessed_keys: Vec<String>,
    /// Number of unreadable client call sites on this line (non-zero only on
    /// unreadable marker rows where `url` is empty).
    pub unreadable_count: usize,
}

/// All HTTP client call site rows extracted from a single source file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScannedRouteSites {
    /// Byte length of the scanned source text.
    pub source_bytes: u64,
    /// Rows in exact source order (by line, unreadable marker before matched sites).
    pub rows: Vec<ScannedRouteSiteRow>,
}

/// Scan `text` for HTTP client call sites (`fetch`, `axios`, `requests`,
/// `httpx`, and HTTP client wrappers) and unreadable dynamic-URL call sites.
pub fn scan_source(text: &str) -> ScannedRouteSites {
    let source_bytes = text.len() as u64;
    // Fast path: every client call pattern requires an opening parenthesis.
    if !text.contains('(') {
        return ScannedRouteSites {
            source_bytes,
            rows: Vec::new(),
        };
    }
    let pat = patterns();
    let lines: Vec<&str> = text.lines().collect();
    let mut rows = Vec::new();

    for (index, line) in lines.iter().enumerate() {
        if !line.contains('(') {
            continue;
        }
        let mut found: Vec<(String, String)> = Vec::new();
        let mut unreadable = 0usize;
        for open in pat.fetch_open.find_iter(line) {
            let call = call_text(&lines, index, open.end());
            match first_string_argument(&call) {
                Some((url, rest)) => {
                    found.push((url, fetch_verb(&rest)));
                }
                None => unreadable += 1,
            }
        }
        for caps in pat.verbed.captures_iter(line) {
            found.push((caps[2].to_string(), caps[1].to_ascii_uppercase()));
        }
        for caps in pat.wrapper_open.captures_iter(line) {
            let whole = caps.get(0).expect("group 0");
            if pat.verbed.is_match(&line[whole.start()..]) {
                // Already read as axios / requests / httpx above.
                continue;
            }
            let call = call_text(&lines, index, whole.end());
            match first_string_argument(&call) {
                // Only a URL-shaped literal is a request: `config.get('timeout')`
                // on a receiver that merely contains `api` is not one.
                Some((url, _))
                    if url.starts_with('/') || url.contains("://") || url.starts_with("${") =>
                {
                    found.push((url, caps[2].to_ascii_uppercase()));
                }
                Some(_) => {}
                None => unreadable += 1,
            }
        }
        let line_no = index + 1;
        if unreadable > 0 {
            rows.push(ScannedRouteSiteRow {
                line: line_no,
                url: String::new(),
                verb: String::new(),
                response_var: String::new(),
                accessed_keys: Vec::new(),
                unreadable_count: unreadable,
            });
        }
        for (url, verb) in found {
            let (response_var, accessed_keys) = extract_response_keys(line_no, &lines);
            rows.push(ScannedRouteSiteRow {
                line: line_no,
                url: url.trim().to_string(),
                verb,
                response_var,
                accessed_keys,
                unreadable_count: 0,
            });
        }
    }

    ScannedRouteSites { source_bytes, rows }
}

/// [`scan_source`] for a file at `path`, with each URL passed through
/// [`crate::secret::literal_value_for`] before it is stored.
///
/// A client call's URL is a string literal the file writes and can carry a
/// credential (`?password=`, `user:pass@host`): a secret file's is withheld
/// and a credential shape anywhere else is redacted, the same rule the
/// extraction's own `http_client_calls` follow, so the indexed route-site rows
/// hold nothing the durable extraction would not.
pub fn scan_source_for_path(path: &str, text: &str) -> ScannedRouteSites {
    let mut scanned = scan_source(text);
    for row in &mut scanned.rows {
        if row.url.is_empty() {
            continue;
        }
        let kept = crate::secret::literal_value_for(path, &row.url);
        if kept != row.url.as_str() {
            let kept = kept.into_owned();
            row.url = kept;
        }
    }
    scanned
}

/// The text of a call from just after its open paren to the matching close,
/// read across lines. Brackets inside string literals do not count; an
/// unterminated call is cut at the bounds above, and what was read is returned.
fn call_text(lines: &[&str], line_index: usize, column: usize) -> String {
    let mut text = String::new();
    let mut depth = 1usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (offset, line) in lines
        .iter()
        .enumerate()
        .skip(line_index)
        .take(CALL_TEXT_LINES)
    {
        let from = if offset == line_index { column } else { 0 };
        for character in line.get(from..).unwrap_or("").chars() {
            if text.len() >= CALL_TEXT_BYTES {
                return text;
            }
            match quote {
                Some(open) => {
                    if escaped {
                        escaped = false;
                    } else if character == '\\' {
                        escaped = true;
                    } else if character == open {
                        quote = None;
                    }
                }
                None => match character {
                    '\'' | '"' | '`' => quote = Some(character),
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return text;
                        }
                    }
                    _ => {}
                },
            }
            text.push(character);
        }
        text.push('\n');
    }
    text
}

/// The leading string literal of a call's arguments and the text after it.
fn first_string_argument(call: &str) -> Option<(String, String)> {
    let trimmed = call.trim_start();
    let quote = trimmed
        .chars()
        .next()
        .filter(|c| matches!(c, '\'' | '"' | '`'))?;
    let body = &trimmed[1..];
    let mut end = None;
    let mut escaped = false;
    for (index, character) in body.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == quote {
            end = Some(index);
            break;
        }
    }
    let end = end?;
    let url = body[..end].trim().to_string();
    (!url.is_empty()).then(|| (url, body[end + 1..].to_string()))
}

/// The verb a `fetch` options object states.
fn fetch_verb(after_url: &str) -> String {
    match patterns().fetch_method.captures(after_url) {
        None => "GET".to_string(),
        Some(caps) => match caps.get(2) {
            Some(verb) => verb.as_str().to_ascii_uppercase(),
            None => "ANY".to_string(),
        },
    }
}

fn extract_response_keys(line: usize, lines: &[&str]) -> (String, Vec<String>) {
    let pat = patterns();
    let end = (line - 1 + SCAN_WINDOW).min(lines.len());
    let window = &lines[line - 1..end];

    let mut response_var = String::new();
    for text in window {
        if let Some(caps) = pat.resp_var.captures(text) {
            response_var = caps[1].to_string();
            break;
        }
    }
    let mut data_var = response_var.clone();
    for text in window {
        if let Some(caps) = pat.json_var.captures(text) {
            if response_var.is_empty() || caps[2] == response_var {
                data_var = caps[1].to_string();
                break;
            }
        }
    }
    let var = if data_var.is_empty() {
        response_var
    } else {
        data_var
    };
    let keys = consumer_keys(window, &var);
    (var, keys)
}

/// Keys a consumer reads off the response, by any of the three spellings.
fn consumer_keys(window: &[&str], response_var: &str) -> Vec<String> {
    let pat = patterns();
    let text = window.join("\n");
    let mut keys: BTreeSet<String> = BTreeSet::new();

    if !response_var.is_empty() {
        let quoted = regex::escape(response_var);
        if let Ok(dot) = Regex::new(&format!(r"\b{quoted}\.(\w+)")) {
            for caps in dot.captures_iter(&text) {
                keys.insert(caps[1].to_string());
            }
        }
        if let Ok(bracket) = Regex::new(&format!(r#"\b{quoted}\s*\[\s*['"](\w+)['"]\s*\]"#)) {
            for caps in bracket.captures_iter(&text) {
                keys.insert(caps[1].to_string());
            }
        }
    }
    for caps in pat.destructure.captures_iter(&text) {
        for part in caps[1].split(',') {
            let name = part.split(':').next().unwrap_or("").trim();
            if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                keys.insert(name.to_string());
            }
        }
    }
    keys.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::WITHHELD_LITERAL_VALUE;

    /// Obviously fake credential planted in client URLs.
    const SENTINEL: &str = "SENTINEL-0nly-n0t-a-real-pw-0000";
    const SOURCE: &str = r#"export async function load() {
  await fetch('/api/items?password=SENTINEL-0nly-n0t-a-real-pw-0000');
  await fetch('https://svc:SENTINEL-0nly-n0t-a-real-pw-0000@example.invalid/api/items');
}
"#;

    #[test]
    fn stored_route_site_urls_are_withheld_like_literals() {
        let secret = scan_source_for_path("secrets/client.ts", SOURCE);
        let secret_urls: Vec<&str> = secret
            .rows
            .iter()
            .filter(|row| row.unreadable_count == 0)
            .map(|row| row.url.as_str())
            .collect();
        assert_eq!(secret_urls.len(), 2, "{secret:?}");
        assert!(secret_urls.iter().all(|url| *url == WITHHELD_LITERAL_VALUE));

        let ordinary = scan_source_for_path("src/client.ts", SOURCE);
        assert!(
            ordinary.rows.iter().all(|row| !row.url.contains(SENTINEL)),
            "{ordinary:?}"
        );
        assert!(
            ordinary
                .rows
                .iter()
                .any(|row| row.url.starts_with("/api/items")),
            "the route path is kept: {ordinary:?}"
        );
    }
}
