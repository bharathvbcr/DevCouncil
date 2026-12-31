//! Pure-text HTTP client call site scanner shared by indexing (`devmap-store`)
//! and query fallback (`devmap-query`).
//!
//! Ungated: depends only on `regex`, so `--no-default-features` query builds
//! and full builds share the exact same extraction rules.

use std::collections::BTreeSet;

use regex::Regex;

#[cfg(feature = "parse")]
mod axios;

/// Lines of context read after a call site when looking for response keys.
const SCAN_WINDOW: usize = 40;

/// Longest a call's text is followed: lines and bytes. A request's arguments
/// are a few lines; a runaway paren is a minified bundle or a string with an
/// unbalanced bracket in it.
const CALL_TEXT_LINES: usize = 12;
const CALL_TEXT_BYTES: usize = 2_048;

/// The names that a response of `fetch` or axios has itself. Read off a value
/// that is not known to be the body, they say nothing about its fields.
const RESPONSE_MEMBERS: &[&str] = &[
    "arrayBuffer",
    "blob",
    "body",
    "bodyUsed",
    "bytes",
    "clone",
    "config",
    "data",
    "formData",
    "headers",
    "json",
    "ok",
    "redirected",
    "request",
    "status",
    "statusText",
    "text",
    "type",
    "url",
];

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
            r"(?i)\b(?:axios(?:\.default)?|requests|httpx)\.(get|post|put|patch|delete)\s*(?:<[^()]*>)?\s*\(",
        )
        .unwrap(),
        resp_var: Regex::new(
            r"(?i)(?:const|let|var)\s+(\w+)\s*=\s*(?:await\s+)?(fetch|axios|requests|httpx)",
        )
        .unwrap(),
        json_var: Regex::new(r"(?i)(?:const|let|var)\s+(\w+)\s*=\s*(?:await\s+)?(\w+)\.json\s*\(")
            .unwrap(),
        destructure: Regex::new(r"(?i)const\s*\{\s*([^}]+)\s*\}\s*=\s*(?:await\s+)?").unwrap(),
    })
}

/// One indexed HTTP client call site row (or unreadable-shape marker row when
/// `url` is empty and `unreadable_count > 0`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScannedRouteSites {
    /// Byte length of the scanned source text.
    pub source_bytes: u64,
    /// Rows in exact source order (by line, unreadable marker before matched sites).
    pub rows: Vec<ScannedRouteSiteRow>,
}

/// [`scan_source`] for the file at `path`, with each site as the index may
/// keep or show it. Everything that stores or prints a scanned site goes
/// through [`withhold_site`]; `scan_source` alone sees the text as written.
pub fn scan_file(path: &str, text: &str) -> ScannedRouteSites {
    let mut scanned = scan_source(text);
    #[cfg(feature = "parse")]
    axios::add_body_fields(path, text, &mut scanned.rows);
    for row in &mut scanned.rows {
        withhold_site(path, row);
    }
    scanned
}

/// Leaves of `site` what the index may hold of a call in the file at `path`,
/// and says whether that is less than it held.
///
/// A URL is a string literal the file writes and can carry a credential
/// (`?password=`, `user:pass@host`), and so can a key or a verb. Outside a
/// secret file they follow [`crate::secret::literal_value_for`]. For a secret
/// file see [`withhold_site_values`].
pub fn withhold_site(path: &str, site: &mut ScannedRouteSiteRow) -> bool {
    if crate::secret::is_secret_path(path) {
        return withhold_site_values(site);
    }
    let texts = [&mut site.url, &mut site.verb, &mut site.response_var];
    let mut changed = false;
    for text in texts.into_iter().chain(&mut site.accessed_keys) {
        if let std::borrow::Cow::Owned(kept) = crate::secret::literal_value_for(path, text) {
            changed |= kept != *text;
            *text = kept;
        }
    }
    changed
}

/// [`withhold_site`] for a site that is taken for one of a secret file,
/// whatever its path: where the call is and which verb it uses stay.
///
/// Its URL is a value, a key it reads can be written as one (`r['..']`), and
/// both the keys and the response variable are found by pattern, so also
/// inside a string. A row that counts calls whose URL could not be read has
/// none of these in a fresh scan, and then keeps none.
pub fn withhold_site_values(site: &mut ScannedRouteSiteRow) -> bool {
    let unreadable = site.url.is_empty() && site.unreadable_count > 0;
    let (url, verb) = if unreadable {
        ("", "")
    } else {
        let verb = crate::secret::known_verb(&site.verb);
        (crate::secret::WITHHELD_LITERAL_VALUE, verb)
    };
    let kept = ScannedRouteSiteRow {
        line: site.line,
        url: url.to_string(),
        verb: verb.to_string(),
        response_var: String::new(),
        accessed_keys: Vec::new(),
        unreadable_count: site.unreadable_count,
    };
    let changed = kept != *site;
    *site = kept;
    changed
}

/// Whether a site's URL is the marker a secret file's values are stored as.
/// The marker is not a path: its `<...>` form normalizes to a wildcard
/// segment, which would match any one-segment route.
pub fn site_url_is_withheld(url: &str) -> bool {
    url == crate::secret::WITHHELD_LITERAL_VALUE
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
        let mut verbed = Vec::new();
        for caps in pat.verbed.captures_iter(line) {
            let open = caps.get(0).expect("group 0").end();
            let call = call_text(&lines, index, open);
            if let Some((url, _)) = first_string_argument(&call) {
                found.push((url, caps[1].to_ascii_uppercase()));
                verbed.push(open);
            }
        }
        for caps in pat.wrapper_open.captures_iter(line) {
            let whole = caps.get(0).expect("group 0");
            if verbed.contains(&whole.end()) {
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
        if found.is_empty() {
            continue;
        }
        let (response_var, accessed_keys) = extract_response_keys(line_no, &lines);
        for (url, verb) in found {
            rows.push(ScannedRouteSiteRow {
                line: line_no,
                url: url.trim().to_string(),
                verb,
                response_var: response_var.clone(),
                accessed_keys: accessed_keys.clone(),
                unreadable_count: 0,
            });
        }
    }

    ScannedRouteSites { source_bytes, rows }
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

/// The path that `text` starts with, as `r.data`, and what comes after it within
/// [`CALL_TEXT_BYTES`].
fn path_and_rest(text: &str) -> (&str, &str) {
    let mut end = text.len().min(CALL_TEXT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let text = &text[..end];
    let is_path = |c: char| c.is_alphanumeric() || "_$.?".contains(c);
    text.split_at(text.find(|c: char| !is_path(c)).unwrap_or(text.len()))
}

/// Whether `text` starts with what a function makes of the response, as
/// `parse(r)`, or with `JSON.parse(..)`.
fn is_made_of_response(text: &str, response_var: &str) -> bool {
    let (function, rest) = path_and_rest(text);
    let given = match rest.trim_start().chars().next() {
        Some('(' | '<') if !function.is_empty() => rest.split_once('('),
        _ => None,
    };
    given.is_some_and(|(_, given)| {
        let (first, rest) = path_and_rest(given.trim_start());
        let is_whole = rest.trim_start().starts_with([',', ')']);
        function == "JSON.parse" || (is_whole && !first.is_empty() && first == response_var)
    })
}

/// Whether the expression that `text` starts with is known to be the body of a
/// response: `body_var`, `r.data`, `r.json()`, or a request whose response is
/// turned into it, as in `fetch(url).then(r => r.json())`. An expression that is
/// longer than [`CALL_TEXT_BYTES`] is not known to be one.
fn is_body(text: &str, body_var: &str) -> bool {
    let (path, rest) = path_and_rest(text);
    let rest = rest.trim_start();
    let last = path.rsplit('.').next().unwrap_or_default();
    // The type arguments of a call come before its parens.
    let mut arguments = match rest.chars().next() {
        Some('(' | '<') => rest.split_once('(').map(|(_, rest)| rest),
        _ if path.is_empty() => return false,
        _ => return path == body_var || (last == "data" && path != last),
    };
    let mut method = last;
    while let Some(text) = arguments {
        if method == "json" {
            return true;
        }
        let lines: Vec<&str> = text.lines().take(CALL_TEXT_LINES).collect();
        let call = call_text(&lines, 0, 0);
        if method == "then" && (call.contains(".json(") || call.contains(".data")) {
            return true;
        }
        let after = text.get(call.len()..).and_then(|t| t.strip_prefix(')'));
        let Some(chained) = after.and_then(|t| t.trim_start().strip_prefix('.')) else {
            return false;
        };
        let end = chained.find(|c: char| !c.is_alphanumeric());
        let (name, rest) = chained.split_at(end.unwrap_or(chained.len()));
        method = name;
        arguments = rest.trim_start().strip_prefix('(');
    }
    false
}

fn extract_response_keys(line: usize, lines: &[&str]) -> (String, Vec<String>) {
    let pat = patterns();
    let end = (line - 1 + SCAN_WINDOW).min(lines.len());
    let window = &lines[line - 1..end];

    let text = window.join("\n");

    let mut response_var = String::new();
    let mut request = "";
    let mut line_start = 0;
    for line in window {
        if let Some(caps) = pat.resp_var.captures(line) {
            response_var = caps[1].to_string();
            let start = caps.get(2).map_or(0, |request| request.start());
            request = &text[line_start + start..];
            break;
        }
        line_start += line.len() + 1;
    }
    let mut body_var = String::new();
    for line in window {
        if let Some(caps) = pat.json_var.captures(line) {
            if response_var.is_empty() || caps[2] == response_var {
                body_var = caps[1].to_string();
                break;
            }
        }
    }
    if body_var.is_empty() && is_body(request, "") {
        body_var.clone_from(&response_var);
    }
    let keys = consumer_keys(&text, &response_var, &body_var);
    let var = if body_var.is_empty() {
        response_var
    } else {
        body_var
    };
    (var, keys)
}

/// Keys a consumer reads off the response, by any of the three spellings.
/// `body_var` holds its body, and is empty when no variable is known to.
fn consumer_keys(text: &str, response_var: &str, body_var: &str) -> Vec<String> {
    let pat = patterns();
    let mut keys: BTreeSet<String> = BTreeSet::new();

    let var = if body_var.is_empty() {
        response_var
    } else {
        body_var
    };
    if !var.is_empty() {
        let quoted = regex::escape(var);
        if let Ok(dot) = Regex::new(&format!(r"\b{quoted}\.(\w+)")) {
            for caps in dot.captures_iter(text) {
                keys.insert(caps[1].to_string());
            }
        }
        if let Ok(bracket) = Regex::new(&format!(r#"\b{quoted}\s*\[\s*['"](\w+)['"]\s*\]"#)) {
            for caps in bracket.captures_iter(text) {
                keys.insert(caps[1].to_string());
            }
        }
        if body_var.is_empty() {
            keys.retain(|name| !RESPONSE_MEMBERS.contains(&name.as_str()));
        }
    }
    for caps in pat.destructure.captures_iter(text) {
        let source = &text[caps.get(0).map_or(0, |whole| whole.end())..];
        let mut from_body = None;
        for part in caps[1].split(',') {
            let name = part.split(':').next().unwrap_or("").trim();
            if !name.is_empty()
                && name.chars().all(|c| c.is_alphanumeric() || c == '_')
                && (!RESPONSE_MEMBERS.contains(&name)
                    || *from_body.get_or_insert_with(|| {
                        is_body(source, body_var) || is_made_of_response(source, response_var)
                    }))
            {
                keys.insert(name.to_string());
            }
        }
    }
    keys.into_iter().collect()
}

#[cfg(test)]
mod response_key_tests {
    use super::*;

    /// The keys that each request in `source` is taken to read.
    fn keys(source: &str) -> Vec<Vec<String>> {
        let rows = scan_source(source).rows.into_iter();
        rows.map(|row| row.accessed_keys).collect()
    }

    /// A response has names of its own, and reading one is reading no field.
    #[test]
    fn a_member_of_the_response_is_no_field() {
        for source in [
            "const r = await fetch('/a');\nif (!r.ok) throw new Error(r.statusText);\n",
            "const r = await fetch('/a');\nreturn r.json();\n",
            "const r = await fetch('/a')\nif (r['status'] === 404) return null\nreturn r.json()\n",
            "const r = await fetch('/a', {\n  headers: h(),\n});\nawait r.text();\n",
            "const r = await fetch('/a').catch(() => null);\nr.ok;\n",
            "const r = await fetch('/a').then(check);\nr.ok;\n",
            "const r: Response = await fetch('/a');\nconst { ok } = r;\n",
            "let r;\nr = await fetch('/a');\nconst { ok, status: code } = r;\n",
            "const { ok, status: code } = await window.fetch('/a');\n",
            "fetch('/a').then(async (r) => {\n  const { ok } = r;\n});\n",
            "const r = await axios.get('/a');\nif (r.status !== 200) throw r.headers;\n",
            "const r = await axios.get('/a');\nreturn r.data.name;\n",
            "const { data, status } = await axios.get('/a');\nreturn data.name;\n",
            "const { data } = await api.get('/a');\n",
            "const { data } = await this.$http.get<User>('/a');\n",
            "const r = await api.get('/a');\nconst { data } = r;\n",
            "fetch('/a');\nconst { data } = {};\n",
            "try {\n  const { data } = await axios.get('/a');\n} catch (e) {\n  e.response.data.message;\n}\n",
        ] {
            assert_eq!(keys(source), [Vec::<String>::new()], "{source}");
        }
        let two = "const a = await fetch('/a');\na.ok;\nconst { ok } = await fetch('/b');\n";
        assert_eq!(keys(two), [Vec::<String>::new(), Vec::new()]);
    }

    #[test]
    fn a_call_is_found_with_a_type_and_on_two_lines() {
        let calls = |source| {
            let rows = scan_source(source).rows.into_iter();
            let calls = rows.map(|row| (row.line, row.verb, row.url));
            calls.collect::<Vec<_>>()
        };
        let call = |line, verb: &str, url: &str| (line, verb.to_string(), url.to_string());
        for source in [
            "axios.get<User>('/a');\n",
            "axios.get<Page<User>[]>('/a', { params });\n",
            "axios.get<{ name: string }>(`/a`);\n",
            "axios.default.get<User>(\n  '/a',\n  { params },\n);\n",
            "axios.get(\n  '/a',\n);\n",
            "requests.get(\n    \"/a\",\n)\n",
        ] {
            assert_eq!(calls(source), [call(1, "GET", "/a")], "{source}");
        }
        assert_eq!(calls("axios.get<User>(url);\n"), []);
        // Each call on a line is found once, whichever is first.
        assert_eq!(
            calls("api.post('/a'); axios.get<User>('/b'); requests.put('/c');\n"),
            [
                call(1, "GET", "/b"),
                call(1, "PUT", "/c"),
                call(1, "POST", "/a")
            ]
        );
    }

    /// Off the body the same names are fields, and any other name always is.
    #[test]
    fn a_field_of_the_body_is_read_whatever_its_name() {
        for source in [
            "const r = await fetch('/a');\nif (!r.ok) throw 1;\nconst d = await r.json();\nd.name + d.status;\n",
            "const d = await fetch('/a').then(r => r.json());\nd.name + d['status'];\n",
            "const d = await fetch('/a', { method: 'GET' })\n  .catch(retry)\n  .then((r) => r.json());\nd.name + d.status;\n",
            "const d = await axios.get('/a').then((r) => r.data);\nd.name + d.status;\n",
            "const { name, status } = await fetch('/a').then((r) => r.json());\n",
            "const { name, status } = await api.get<User>('/a').json();\n",
            "const r = await fetch('/a');\nconst { name, status } = await r.json();\n",
            "const r = await fetch('/a');\nconst d = await r.json();\nconst { name, status } = d;\n",
            "const r = await axios.get('/a');\nconst { name, status } = r.data;\n",
        ] {
            assert_eq!(keys(source), [["name", "status"]], "{source}");
        }
    }

    /// A function that is given the response gives back something made of it, and
    /// what is parsed of its text is the body.
    #[test]
    fn a_field_of_what_is_made_of_the_response_is_read() {
        for source in [
            "const r = await fetch('/a');\nconst { data, status } = await parse(r);\n",
            "const r = await fetch('/a');\nconst { data, status } = await parse<User>( r, true );\n",
            "const r = await fetch('/a');\nconst { data, status } = JSON.parse(await r.text());\n",
        ] {
            assert_eq!(keys(source), [["data", "status"]], "{source}");
        }
        for other in ["parse(rows)", "parse(q, r)", "useR()"] {
            let source = format!("const r = await fetch('/a');\nconst {{ data }} = {other};\n");
            assert_eq!(keys(&source), [Vec::<String>::new()], "{source}");
        }
    }

    /// The text after a line is the same for every call on it.
    #[test]
    fn many_calls_on_a_long_line_are_read_in_time() {
        let source = "const r=await axios.get('/a');r.name;".repeat(6_000);
        let started = std::time::Instant::now();
        let found = keys(&source);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(found.len(), 6_000);
        assert!(found.iter().all(|keys| *keys == ["name"]));
    }

    /// The index holds these keys, and an unchanged file is not read again.
    #[test]
    fn the_keys_of_an_index_of_schema_160_are_not_used() {
        let schema: u32 = crate::cache::EXTRACTION_SCHEMA_VERSION.parse().unwrap();
        assert!(schema > 160, "{schema}");
    }

    /// The body can be meant here, so only the names that a response has too are
    /// left out.
    #[test]
    fn a_source_that_can_be_the_response_gives_its_other_names() {
        for source in [
            "const { name, status } = await api.get('/a');\n",
            "const r = await fetch('/a');\nr.name + r.status;\n",
        ] {
            assert_eq!(keys(source), [["name"]], "{source}");
        }
    }
}

#[cfg(test)]
mod withheld_url_tests {
    use super::*;
    use crate::secret::WITHHELD_LITERAL_VALUE;

    /// Assembled at run time, and shaped unlike a placeholder, so the
    /// credential-shape rule sees a value.
    fn password() -> String {
        ["q7", "Rw", "zK", "39", "vL", "tB", "x4", "Hn"].concat()
    }

    /// A scanned site's URL follows the literal rule: withheld in a secret
    /// file, credential shape redacted elsewhere, untouched otherwise. The
    /// unreadable-shape marker row keeps its empty URL.
    #[test]
    fn scan_file_withholds_credentials_in_site_urls() {
        let password = password();
        let query = ["pass", "word=", &password].concat();
        let source = format!(
            "export async function load(u) {{\n  const res = await fetch('/api/items?{query}');\n  await fetch(u);\n  return res;\n}}\n"
        );
        let raw = scan_source(&source);
        assert!(
            raw.rows.iter().any(|row| row.url.contains(&password)),
            "premise: the scan reads the URL as written: {raw:?}"
        );

        let withheld = scan_file("secrets/client.ts", &source);
        assert_eq!(withheld.rows.len(), raw.rows.len());
        assert_eq!(withheld.source_bytes, raw.source_bytes);
        // Nothing of a row is printed: a failure here means it holds the value.
        for row in &withheld.rows {
            if row.unreadable_count > 0 {
                assert!(row.url.is_empty());
            } else {
                assert!(row.url == WITHHELD_LITERAL_VALUE);
                assert!(site_url_is_withheld(&row.url));
            }
        }

        let ordinary = scan_file("src/client.ts", &source);
        let urls: Vec<&str> = ordinary
            .rows
            .iter()
            .filter(|row| !row.url.is_empty())
            .map(|row| row.url.as_str())
            .collect();
        assert_eq!(urls.len(), 1, "{ordinary:?}");
        assert!(!urls[0].contains(&password), "{urls:?}");
        assert!(urls[0].starts_with("/api/items?"), "{urls:?}");
        assert!(!site_url_is_withheld(urls[0]));

        let plain = "fetch('/api/items?page=2');\n";
        assert_eq!(scan_file("src/client.ts", plain), scan_source(plain));
    }

    /// Every other text of a site is the file's as well: the keys it reads, by
    /// each of their spellings, the variable, and a verb that is none.
    #[test]
    fn scan_file_keeps_no_text_of_a_call_in_a_secret_file() {
        let source = "\
const hidden_var = await fetch('/api/items', { method: 'hidden_verb' });
use(hidden_var['hidden_quoted'], hidden_var.hidden_dotted);
const { hidden_part, other: hidden_name } = await hidden_var.json();
await fetch(u);
await axios.post('/api/hidden');
";
        let raw = scan_source(source);
        let shown = format!("{raw:?}").to_lowercase();
        for text in [
            "hidden_var",
            "hidden_verb",
            "hidden_quoted",
            "hidden_dotted",
            "hidden_part",
            "/api/hidden",
        ] {
            assert!(shown.contains(text), "premise, {text}: {raw:?}");
        }
        assert_eq!(scan_file("src/client.ts", source), raw, "an ordinary file");

        let mut kept = scan_file("secrets/client.ts", source);
        assert!(
            !format!("{kept:?}").to_lowercase().contains("hidden"),
            "{kept:?}"
        );
        let rows: Vec<_> = kept
            .rows
            .iter()
            .map(|row| (row.line, row.verb.as_str(), row.unreadable_count))
            .collect();
        assert_eq!(rows, [(1, "ANY", 0), (4, "", 1), (5, "POST", 0)]);
        for row in &mut kept.rows {
            assert!(row.accessed_keys.is_empty() && row.response_var.is_empty());
            assert!(!withhold_site("secrets/client.ts", row), "it is stable");
        }
        // A fresh scan leaves these empty; what wrote an old row is not known.
        let mut old = kept.rows[1].clone();
        old.verb = "HIDDEN".to_string();
        old.response_var = "hidden".to_string();
        old.accessed_keys = vec!["hidden".to_string()];
        assert!(withhold_site_values(&mut old));
        assert_eq!(old, kept.rows[1]);
    }
}
