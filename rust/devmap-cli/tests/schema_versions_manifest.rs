//! `protocols/schema-versions/v1.json` is the machine-readable manifest of every
//! schema and format version DevCouncil owns. Every crate constant must stay
//! pinned to this manifest, and every `pub const *SCHEMA*`, `STACK_FORMAT_VERSION`,
//! or `RESOLUTION_REUSE_EPOCH` across `rust/*/src/**/*.rs` must be registered in
//! `v1.json` (or explicitly allowlisted below) so cross-repo parity checks (such
//! as Waylode's `scripts/check-schema-parity.mjs`) never drift from the Rust
//! workspace.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use devmap_extract::cache::EXTRACTION_SCHEMA_VERSION;
use devmap_query::code_graph::CODE_GRAPH_SCHEMA_VERSION;
use devmap_query::stacked::STACK_FORMAT_VERSION;
use devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH;
use devmap_store::schema::{CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use serde_json::Value;

/// Explicit, documented allowlist for non-version constants (SQL DDL strings,
/// compatibility tables, or legacy refusal sentinels) that match the workspace
/// schema-constant name scan but are not DevCouncil-owned schema version numbers.
const ALLOWLIST: &[(&str, &str, &str)] = &[
    (
        "dc-store/src/schema.rs",
        "SCHEMA",
        "SQLite DDL string, not a schema version number",
    ),
    (
        "devmap-store/src/schema.rs",
        "CREATE_SCHEMA_V3",
        "Legacy SQLite DDL string, not a schema version number",
    ),
    (
        "devmap-store/src/schema.rs",
        "SCHEMA_READER_FLOORS",
        "Compatibility floor table derived from schema history, not a standalone version constant",
    ),
    (
        "devmap-store/src/schema.rs",
        "FRESH_SCHEMA_BATCHES",
        "DDL batch list for fresh store creation, not a schema version number",
    ),
    (
        "devmap-store/src/schema.rs",
        "PYTHON_INDEX_SCHEMA_VERSION",
        "Legacy Python engine refusal sentinel; DevCouncil never writes this schema",
    ),
];

fn rust_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("devmap-cli lives under rust/")
        .to_path_buf()
}

fn manifest() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocols/schema-versions/v1.json"
    );
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

fn manifest_int(root: &Value, path: &[&str]) -> i64 {
    let mut cur = root;
    for segment in path {
        cur = cur.get(*segment).unwrap_or_else(|| {
            panic!(
                "protocols/schema-versions/v1.json missing path {}",
                path.join(".")
            )
        });
    }
    if let Some(n) = cur.as_i64() {
        return n;
    }
    if let Some(s) = cur.as_str() {
        return s.parse::<i64>().unwrap_or_else(|e| {
            panic!(
                "protocols/schema-versions/v1.json {} = {s:?} is not an integer string: {e}",
                path.join(".")
            )
        });
    }
    panic!(
        "protocols/schema-versions/v1.json {} = {cur} is neither an integer nor an integer string",
        path.join(".")
    );
}

fn compiled_constants() -> BTreeMap<(&'static str, &'static str), i64> {
    BTreeMap::from([
        (
            ("devmap-store/src/schema.rs", "CURRENT_SCHEMA_VERSION"),
            i64::from(CURRENT_SCHEMA_VERSION),
        ),
        (
            ("devmap-store/src/schema.rs", "MIN_READER_SCHEMA_VERSION"),
            i64::from(MIN_READER_SCHEMA_VERSION),
        ),
        (
            ("devmap-extract/src/cache.rs", "EXTRACTION_SCHEMA_VERSION"),
            EXTRACTION_SCHEMA_VERSION
                .parse::<i64>()
                .expect("EXTRACTION_SCHEMA_VERSION must be a base-10 integer"),
        ),
        (
            (
                "devmap-query/src/code_graph.rs",
                "CODE_GRAPH_SCHEMA_VERSION",
            ),
            i64::from(CODE_GRAPH_SCHEMA_VERSION),
        ),
        (
            (
                "devmap-resolve/src/resolver/resolve_all.rs",
                "RESOLUTION_REUSE_EPOCH",
            ),
            RESOLUTION_REUSE_EPOCH
                .parse::<i64>()
                .expect("RESOLUTION_REUSE_EPOCH must be a base-10 integer"),
        ),
        (
            ("devmap-query/src/stacked.rs", "STACK_FORMAT_VERSION"),
            i64::from(STACK_FORMAT_VERSION),
        ),
        (
            ("dc-store/src/lib.rs", "SCHEMA_VERSION"),
            i64::from(dc_store::SCHEMA_VERSION),
        ),
        (
            ("dc-store/src/workbench/mod.rs", "WORKBENCH_SCHEMA"),
            dc_store::workbench::WORKBENCH_SCHEMA,
        ),
        (
            ("dc-verify/src/lib.rs", "SCHEMA_VERSION"),
            i64::from(dc_verify::SCHEMA_VERSION),
        ),
        (
            ("dc-evidence/src/lib.rs", "SCHEMA_VERSION"),
            i64::from(dc_evidence::SCHEMA_VERSION),
        ),
        (
            ("dc-grep/src/lib.rs", "SCHEMA_VERSION"),
            i64::from(dc_grep::SCHEMA_VERSION),
        ),
        (
            ("dc-grep/src/index.rs", "CACHE_SCHEMA"),
            i64::from(dc_grep::CACHE_SCHEMA),
        ),
        (
            ("dc-grep/src/lexical/store.rs", "SCHEMA"),
            i64::from(dc_grep::LEXICAL_STORE_SCHEMA),
        ),
        (
            ("dc-grep/src/lexical/ingest.rs", "ENCODED_SCHEMA"),
            i64::from(dc_grep::ENCODED_SCHEMA),
        ),
        (
            ("dc-redact-cli/src/lib.rs", "SCHEMA_VERSION"),
            i64::from(dc_redact_cli::SCHEMA_VERSION),
        ),
    ])
}

#[test]
fn manifest_pins_every_devmap_schema_and_format_constant() {
    let m = manifest();
    let description = m["description"].as_str().unwrap_or("");
    assert!(
        !description.contains("No consumer reads this file yet"),
        "manifest description still claims no consumer reads v1.json: {description}"
    );

    let components = m["components"]
        .as_object()
        .expect("protocols/schema-versions/v1.json must define a `components` object");
    assert!(
        !components.is_empty(),
        "protocols/schema-versions/v1.json `components` must not be empty"
    );

    let compiled = compiled_constants();
    let root = rust_root();
    let mut seen_compiled = BTreeSet::new();

    for (key, entry) in components {
        let label = entry["label"]
            .as_str()
            .unwrap_or_else(|| panic!("components.{key} missing string `label`"));
        assert!(
            !label.is_empty(),
            "components.{key}.label must be non-empty"
        );

        let file = entry["file"]
            .as_str()
            .unwrap_or_else(|| panic!("components.{key} missing string `file`"));
        let constant = entry["constant"]
            .as_str()
            .unwrap_or_else(|| panic!("components.{key} missing string `constant`"));
        let manifest_path: Vec<&str> = entry["manifest_path"]
            .as_array()
            .unwrap_or_else(|| panic!("components.{key} missing array `manifest_path`"))
            .iter()
            .map(|v| {
                v.as_str().unwrap_or_else(|| {
                    panic!("components.{key}.manifest_path entries must be strings")
                })
            })
            .collect();
        assert!(
            !manifest_path.is_empty(),
            "components.{key}.manifest_path must be non-empty"
        );

        let full_path = root.join(file);
        assert!(
            full_path.is_file(),
            "components.{key}.file points to missing source file: {}",
            full_path.display()
        );

        let manifest_value = manifest_int(&m, &manifest_path);
        let compiled_value = compiled.get(&(file, constant)).unwrap_or_else(|| {
            panic!(
                "components.{key} ({file}::{constant}) is not wired into compiled_constants() in schema_versions_manifest.rs"
            )
        });
        assert_eq!(
            manifest_value,
            *compiled_value,
            "v1.json {} disagrees with compiled constant {}::{}",
            manifest_path.join("."),
            file,
            constant
        );
        seen_compiled.insert((file.to_string(), constant.to_string()));
    }

    for (file, constant) in compiled.keys() {
        assert!(
            seen_compiled.contains(&((*file).to_string(), (*constant).to_string())),
            "compiled constant {file}::{constant} is missing from v1.json `components`"
        );
    }
}

/// Blanks line comments, nested block comments, and string literals (keeping
/// newlines) so declarations quoted in docs or strings are never mistaken for
/// live `pub const` items.
fn strip_comments_and_strings(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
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
        } else if bytes[i] == b'r'
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            if let Some((hashes, quote_idx)) = raw_string_prefix(bytes, i) {
                out.push('"');
                i = quote_idx + 1;
                while i < len {
                    if bytes[i] == b'"'
                        && i + hashes < len
                        && bytes[i + 1..=i + hashes].iter().all(|&b| b == b'#')
                    {
                        i += 1 + hashes;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                out.push('"');
            } else {
                out.push('r');
                i += 1;
            }
        } else if bytes[i] == b'"' {
            out.push('"');
            i += 1;
            while i < len && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        out.push('\n');
                    }
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            if i < len {
                i += 1;
            }
            out.push('"');
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn raw_string_prefix(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut j = start + 1;
    let mut hashes = 0usize;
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

/// Removes items gated by `#[cfg(test)]` (both `{ ... }` blocks and `;`-ended
/// items) from already comment/string-stripped Rust source.
fn strip_cfg_test_items(text: &str) -> String {
    let bytes = text.as_bytes();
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
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn match_cfg_test_attr(bytes: &[u8], start: usize) -> Option<usize> {
    if !bytes[start..].starts_with(b"#[") {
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

fn find_pub_schema_constants(source: &str) -> Vec<String> {
    let cleaned = strip_cfg_test_items(&strip_comments_and_strings(source));
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut found = Vec::new();
    let mut i = 0;
    while i < len {
        if bytes[i..].starts_with(b"pub")
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut j = i + 3;
            if j < len && bytes[j].is_ascii_whitespace() {
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes[j..].starts_with(b"const") {
                    let after_const = j + 5;
                    if after_const < len && bytes[after_const].is_ascii_whitespace() {
                        let mut k = after_const;
                        while k < len && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        let name_start = k;
                        while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
                            k += 1;
                        }
                        let name = &cleaned[name_start..k];
                        let mut m = k;
                        while m < len && bytes[m].is_ascii_whitespace() {
                            m += 1;
                        }
                        if m < len
                            && bytes[m] == b':'
                            && !name.is_empty()
                            && (name.contains("SCHEMA")
                                || name == "STACK_FORMAT_VERSION"
                                || name == "RESOLUTION_REUSE_EPOCH")
                        {
                            found.push(name.to_string());
                        }
                        i = k;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    found
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn workspace_schema_constants_are_all_registered() {
    let m = manifest();
    let components = m["components"]
        .as_object()
        .expect("protocols/schema-versions/v1.json must define `components`");

    let registered: BTreeSet<(String, String)> = components
        .values()
        .map(|entry| {
            (
                entry["file"].as_str().unwrap().to_string(),
                entry["constant"].as_str().unwrap().to_string(),
            )
        })
        .collect();

    let allowlisted: BTreeSet<(String, String)> = ALLOWLIST
        .iter()
        .map(|(file, name, _reason)| ((*file).to_string(), (*name).to_string()))
        .collect();

    let root = rust_root();
    let mut rs_files = Vec::new();
    for entry in std::fs::read_dir(&root).expect("read rust/ dir") {
        let crate_dir = entry.expect("crate dir entry").path();
        if !crate_dir.is_dir() {
            continue;
        }
        let crate_name = crate_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if matches!(crate_name, "target" | "fuzz") {
            continue;
        }
        let src_dir = crate_dir.join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut rs_files);
        }
    }
    rs_files.sort();
    assert!(
        !rs_files.is_empty(),
        "expected Rust source files under {}",
        root.display()
    );

    let mut unregistered = Vec::new();
    let mut found_all = BTreeSet::new();

    for path in rs_files {
        let rel = path
            .strip_prefix(&root)
            .expect("under rust/")
            .to_string_lossy()
            .replace('\\', "/");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        for name in find_pub_schema_constants(&source) {
            let pair = (rel.clone(), name);
            found_all.insert(pair.clone());
            if !registered.contains(&pair) && !allowlisted.contains(&pair) {
                unregistered.push(format!("{}::{}", pair.0, pair.1));
            }
        }
    }

    assert!(
        unregistered.is_empty(),
        "Found unregistered schema/format constants in rust/*/src/**/*.rs.\n\
         Register them in protocols/schema-versions/v1.json (and compiled_constants() in schema_versions_manifest.rs) \
         or add an explicit documented ALLOWLIST entry if non-version:\n  - {}",
        unregistered.join("\n  - ")
    );

    // Also guard against stale allowlist entries that no longer exist.
    for (file, name, _reason) in ALLOWLIST {
        assert!(
            found_all.contains(&((*file).to_string(), (*name).to_string())),
            "stale ALLOWLIST entry {file}::{name} no longer exists in rust/*/src/**/*.rs"
        );
    }
}
