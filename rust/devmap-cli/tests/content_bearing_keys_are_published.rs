//! Which JSON keys carry file text, held to real output.
//!
//! A host's read gate treats the values under
//! `devmap_query::model::CONTENT_BEARING_KEYS` as repository content and every
//! other string as metadata. That only holds if no command puts file text under
//! a key outside the list. This plants distinctive tokens in a fixture's bodies,
//! signatures and literals, runs the commands, and walks every string in every
//! answer. It also pins the `withheld` marker: a secret-path file's content key
//! is empty *and* says why, and an ordinary file has no such key.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use devmap_query::model::{is_content_bearing_path, CONTENT_BEARING_KEYS, PATH_KEYS};
use serde_json::Value;

/// Text that exists only inside a file's bytes: in a body, a literal, a
/// parameter name. None of it is a symbol, path or other metadata devmap names.
const BODY_TOKEN: &str = "bodytoken_zq81";
const LITERAL_TOKEN: &str = "literaltoken_zq82";
const SIGNATURE_TOKEN: &str = "sigtoken_zq83";
const SECRET_TOKEN: &str = "secrettoken_zq84";
/// A call's receiver is the expression the call was made on, copied out of the
/// file (up to 64 characters), in an ordinary file and in a secret path.
const RECEIVER_TOKEN: &str = "rcvtoken_zq93";
const SECRET_RECEIVER_TOKEN: &str = "secrettoken_zq97";

const SOURCES: &[(&str, &str)] = &[
    ("go.mod", "module fx\n\ngo 1.22\n"),
    (
        "src/app.go",
        "package src\n\nimport \"fx/secrets\"\n\n// bodytoken_zq81\nfunc LoadConfig(sigtoken_zq83 string) string {\n\tprintln(\"literaltoken_zq82\")\n\treturn secrets.OpenVault()\n}\n\nfunc Main() string {\n\treturn LoadConfig(\"x\")\n}\n",
    ),
    (
        "src/lib.rs",
        "pub fn compute(sigtoken_zq83: u32) -> u32 {\n    sigtoken_zq83 // bodytoken_zq81\n}\n",
    ),
    (
        "src/app_test.go",
        "package src\n\nimport \"testing\"\n\nfunc TestMain1(t *testing.T) {\n\tMain()\n}\n",
    ),
    (
        "src/recv.rs",
        "pub fn resolve_with(v: u8) -> u8 {\n    v\n}\n\npub fn plain(v: u8) -> u8 {\n    External { key: \"rcvtoken_zq93\" }.resolve_with(v)\n}\n",
    ),
    (
        "secrets/keys.rs",
        "pub fn unseal() -> u8 {\n    Vault { token: \"secrettoken_zq97\" }.resolve_with(1)\n}\n",
    ),
    (
        "secrets/vault.go",
        "package secrets\n\nfunc OpenVault() string {\n\treturn \"secrettoken_zq84\"\n}\n",
    ),
];

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn run(root: &Path, args: &[&str]) -> Output {
    let output = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"));
    assert!(
        output.status.success(),
        "devmap {args:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn fixture() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "devmap-content-keys-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    for (path, body) in SOURCES {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "t@example.invalid"],
        vec!["config", "user.name", "t"],
        vec!["add", "-A"],
        vec!["commit", "-qm", "fixture"],
    ] {
        let out = Command::new("git")
            .args(&args)
            .current_dir(&root)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let root = root.canonicalize().unwrap();
    run(&root, &["build"]);
    root
}

fn run_with_stdin(root: &Path, args: &[&str], stdin_text: &str) -> Output {
    let mut child = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"));
    child
        .stdin
        .as_mut()
        .expect("stdin piped")
        .write_all(stdin_text.as_bytes())
        .unwrap_or_else(|error| panic!("write stdin for devmap {args:?}: {error}"));
    let output = child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("wait devmap {args:?}: {error}"));
    assert!(
        output.status.success(),
        "devmap {args:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn json(root: &Path, args: &[&str]) -> Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let output = run(root, &full);
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("devmap {full:?} is not one JSON value: {error}"))
}

fn json_with_stdin(root: &Path, args: &[&str], stdin_text: &str) -> Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let output = run_with_stdin(root, &full, stdin_text);
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("devmap {full:?} is not one JSON value: {error}"))
}

fn object_path(map: &serde_json::Map<String, Value>) -> Option<&str> {
    PATH_KEYS.iter().find_map(|key| {
        map.get(*key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    })
}

/// Content-bearing JSON paths that have neither a local nor an inherited file
/// path key (`file_path`, `path`, `source_file`, `file`).
fn unattributed_content_paths(value: &Value) -> Vec<String> {
    fn walk(value: &Value, inherited_path: Option<&str>, path: &str, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                let effective_path = object_path(map).or(inherited_path);
                for (name, child) in map {
                    let child_path = format!("{path}.{name}");
                    if child.is_string()
                        && is_content_bearing_path(&child_path)
                        && effective_path.is_none()
                    {
                        out.push(child_path.clone());
                    }
                    walk(child, effective_path, &child_path, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, inherited_path, path, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, None, "$", &mut out);
    out
}

/// JSON paths of objects that carry a content-bearing string without carrying a
/// non-empty local path key from `PATH_KEYS` on the same object.
fn unattributable_content_objects(value: &Value) -> Vec<String> {
    fn walk(value: &Value, path: &str, out: &mut Vec<String>) {
        match value {
            Value::Array(items) => {
                for item in items {
                    walk(item, path, out);
                }
            }
            Value::Object(map) => {
                let has_local_path = PATH_KEYS.iter().any(|key| {
                    map.get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                });
                for (name, child) in map {
                    let child_path = format!("{path}.{name}");
                    if child.is_string() && is_content_bearing_path(&child_path) && !has_local_path
                    {
                        out.push(child_path.clone());
                    }
                    walk(child, &child_path, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, "$", &mut out);
    out
}

/// Every (key path, key, string) in `value`. A string inside an array is
/// attributed to the key that holds the array.
fn strings<'a>(value: &'a Value, key: &str, path: &str, out: &mut Vec<(String, String, &'a str)>) {
    match value {
        Value::String(text) => out.push((path.to_string(), key.to_string(), text)),
        Value::Array(items) => {
            for item in items {
                strings(item, key, path, out);
            }
        }
        Value::Object(map) => {
            for (name, child) in map {
                strings(child, name, &format!("{path}.{name}"), out);
            }
        }
        _ => {}
    }
}

/// Paths of strings that hold `tokens` under a key outside `CONTENT_BEARING_KEYS`.
fn leaks(value: &Value, tokens: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    strings(value, "", "$", &mut found);
    found
        .into_iter()
        .filter(|(path, _, text)| {
            !is_content_bearing_path(path) && tokens.iter().any(|token| text.contains(token))
        })
        .map(|(path, _, _)| path)
        .collect()
}

/// Paths of every content-bearing key's string that holds one of `tokens`.
fn carried(value: &Value, tokens: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    strings(value, "", "$", &mut found);
    found
        .into_iter()
        .filter(|(path, _, text)| {
            is_content_bearing_path(path) && tokens.iter().any(|token| text.contains(token))
        })
        .map(|(path, _, _)| path)
        .collect()
}

/// Paths of every string, under any key, that holds `tokens`. A failure
/// message names where secret text surfaced by path rather than printing the
/// answer, because the answer is exactly what would carry that text.
fn token_paths(value: &Value, tokens: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    strings(value, "", "$", &mut found);
    found
        .into_iter()
        .filter(|(_, _, text)| tokens.iter().any(|token| text.contains(token)))
        .map(|(path, _, _)| path)
        .collect()
}

/// The keys an answer object carries, for failure messages that must not print
/// the values of a secret-path answer.
fn keys_of(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

const ALL_TOKENS: &[&str] = &[
    BODY_TOKEN,
    LITERAL_TOKEN,
    SIGNATURE_TOKEN,
    SECRET_TOKEN,
    RECEIVER_TOKEN,
    SECRET_RECEIVER_TOKEN,
];

/// The walker is only worth anything if it can fail: file text under an
/// unlisted key is reported, under a listed key it is not.
#[test]
fn the_walker_reports_file_text_under_an_unlisted_key() {
    let bad: Value = serde_json::json!({"items": [{"note": "x bodytoken_zq81 y"}]});
    assert_eq!(leaks(&bad, ALL_TOKENS), vec!["$.items.note".to_string()]);
    let good: Value = serde_json::json!({"items": [{"source": "x bodytoken_zq81 y"}]});
    assert!(leaks(&good, ALL_TOKENS).is_empty());

    let unattributed: Value = serde_json::json!({"items": [{"signature": "fn f()"}]});
    assert_eq!(
        unattributed_content_paths(&unattributed),
        vec!["$.items.signature".to_string()]
    );
    let attributed: Value =
        serde_json::json!({"file": "src/lib.rs", "items": [{"signature": "fn f()"}]});
    assert!(unattributed_content_paths(&attributed).is_empty());
}

#[test]
fn file_text_appears_only_under_published_content_keys() {
    let root = fixture();
    let ordinary_preview_candidate = "pub fn compute(updated: u64) -> u64 {\n    updated\n}\n";
    let secret_preview_candidate =
        "package secrets\n\nfunc OpenVault(updated int) string {\n\treturn \"candidate\"\n}\n";
    let answers: Vec<(&str, Value)> = vec![
        (
            "explore LoadConfig",
            json(&root, &["explore", "LoadConfig"]),
        ),
        ("explore OpenVault", json(&root, &["explore", "OpenVault"])),
        ("impact LoadConfig", json(&root, &["impact", "LoadConfig"])),
        ("impact OpenVault", json(&root, &["impact", "OpenVault"])),
        (
            "impact resolve_with",
            json(&root, &["impact", "resolve_with"]),
        ),
        (
            "explore resolve_with",
            json(&root, &["explore", "resolve_with"]),
        ),
        ("trace", json(&root, &["trace", "Main", "OpenVault"])),
        ("affected", json(&root, &["affected", "LoadConfig"])),
        (
            "ask --evidence",
            json(&root, &["ask", "--evidence", "load config"]),
        ),
        ("search", json(&root, &["search", "LoadConfig"])),
        ("skeleton", json(&root, &["skeleton", "src/lib.rs"])),
        ("literals", json(&root, &["literals", "literaltoken"])),
        (
            "preview ordinary",
            json_with_stdin(
                &root,
                &["preview", "--file", "src/lib.rs", "--content", "-"],
                ordinary_preview_candidate,
            ),
        ),
        (
            "preview secret",
            json_with_stdin(
                &root,
                &["preview", "--file", "secrets/vault.go", "--content", "-"],
                secret_preview_candidate,
            ),
        ),
    ];
    for (label, answer) in &answers {
        let found = leaks(answer, ALL_TOKENS);
        assert!(
            found.is_empty(),
            "{label}: file text under keys outside CONTENT_BEARING_KEYS: {found:?}\n{answer}"
        );
        let unattributed = unattributed_content_paths(answer);
        assert!(
            unattributed.is_empty(),
            "{label}: content-bearing keys without an attributable file path: {unattributed:?}\n{answer}"
        );
        let unattributable = unattributable_content_objects(answer);
        assert!(
            unattributable.is_empty(),
            "{label}: content-bearing object missing local path key from PATH_KEYS: {unattributable:?}\n{answer}"
        );
    }
    // The positive side: the listed keys really do carry the text, so the
    // list is not passing by never being exercised.
    let by = |label: &str| &answers.iter().find(|(l, _)| *l == label).unwrap().1;
    assert!(!carried(by("explore LoadConfig"), &[BODY_TOKEN, LITERAL_TOKEN]).is_empty());
    assert!(!carried(by("ask --evidence"), &[BODY_TOKEN, LITERAL_TOKEN]).is_empty());
    assert!(!carried(by("skeleton"), &[SIGNATURE_TOKEN]).is_empty());
    assert!(!carried(by("literals"), &[LITERAL_TOKEN]).is_empty());
    assert_eq!(
        carried(by("preview ordinary"), &[SIGNATURE_TOKEN]),
        vec!["$.symbols.was".to_string()]
    );
    // Ordinary preview carries no withheld marker; secret preview withholds on-disk `was`.
    let ordinary_symbols = by("preview ordinary")["symbols"].as_array().unwrap();
    assert!(!ordinary_symbols.is_empty());
    for sym in ordinary_symbols {
        assert!(
            sym.get("withheld").is_none(),
            "ordinary preview symbol unexpectedly marked withheld: {sym}"
        );
    }
    let secret_preview = by("preview secret");
    let secret_symbols = secret_preview["symbols"].as_array().unwrap();
    let open_vault = secret_symbols
        .iter()
        .find(|sym| sym["symbol_name"] == "OpenVault")
        .unwrap_or_else(|| {
            panic!(
                "no OpenVault symbol among {} secret preview symbols",
                secret_symbols.len()
            )
        });
    assert!(
        open_vault.get("was").is_none(),
        "secret preview must withhold on-disk `was`; symbol keys: {:?}",
        keys_of(open_vault)
    );
    assert_eq!(
        open_vault["withheld"],
        "secret_path",
        "secret preview must mark withheld=secret_path; symbol keys: {:?}",
        keys_of(open_vault)
    );
    assert!(
        !secret_preview.to_string().contains(SECRET_TOKEN),
        "secret text reached preview answer at {:?}",
        token_paths(secret_preview, &[SECRET_TOKEN])
    );
    // A receiver is file text and is published as such.
    assert_eq!(
        carried(by("impact resolve_with"), &[RECEIVER_TOKEN]),
        vec!["$.unresolved_namesakes.sites.receiver".to_string()]
    );
    // Graph answers carry no content key at all.
    for label in ["impact LoadConfig", "trace", "affected"] {
        let mut found = Vec::new();
        strings(by(label), "", "$", &mut found);
        assert!(
            found
                .iter()
                .all(|(path, _, _)| !is_content_bearing_path(path)),
            "{label} carries a content-bearing key"
        );
    }
    // `evidence.source` is provenance, not content.
    let mut found = Vec::new();
    strings(by("impact LoadConfig"), "", "$", &mut found);
    let provenance: Vec<&str> = found
        .iter()
        .filter(|(path, _, _)| path.ends_with(".evidence.source"))
        .map(|(_, _, text)| *text)
        .collect();
    assert!(
        !provenance.is_empty(),
        "no evidence.source in impact output"
    );
    for value in provenance {
        assert!(
            ["Resolver", "Stored", "Reconstructed"].contains(&value),
            "evidence.source {value:?} is not provenance"
        );
    }
}

/// A secret-path definition says its text was withheld; an ordinary one does
/// not, and its text is there.
#[test]
fn a_secret_path_definition_carries_the_withheld_marker_and_a_normal_one_does_not() {
    let root = fixture();

    let withheld_explore = json(&root, &["explore", "OpenVault"]);
    let item = &withheld_explore["definitions"]["items"][0];
    assert_eq!(item["file_path"], "secrets/vault.go");
    assert_eq!(
        item["source"], "",
        "the text of a secret file is not emitted"
    );
    assert_eq!(item["withheld"], "secret_path");

    let plain = json(&root, &["explore", "LoadConfig"]);
    let item = &plain["definitions"]["items"][0];
    assert!(item["source"].as_str().unwrap().contains("func LoadConfig"));
    assert!(
        item.get("withheld").is_none(),
        "an ordinary file carries no withheld key: {item}"
    );

    let evidence = json(&root, &["ask", "--evidence", "open vault"]);
    let units = evidence["files"][0]["units"].as_array().unwrap();
    assert!(!units.is_empty());
    for unit in units {
        assert_eq!(unit["source_span"], "", "unit keys: {:?}", keys_of(unit));
        assert_eq!(
            unit["withheld"],
            "secret_path",
            "unit keys: {:?}",
            keys_of(unit)
        );
    }
    let normal = json(&root, &["ask", "--evidence", "load config"]);
    for file in normal["files"].as_array().unwrap() {
        for unit in file["units"].as_array().unwrap() {
            assert!(unit.get("withheld").is_none(), "{unit}");
        }
    }

    for answer in [&withheld_explore, &evidence] {
        assert!(
            !answer.to_string().contains(SECRET_TOKEN),
            "secret text reached the answer"
        );
    }
}

/// An unresolved site in a secret path keeps its (empty) receiver and says why;
/// one in an ordinary file carries the receiver text and no marker. No prose in
/// the answer repeats either.
#[test]
fn a_secret_path_receiver_is_withheld_and_an_ordinary_one_is_published() {
    let root = fixture();
    let impact = json(&root, &["impact", "resolve_with"]);
    let sites = impact["unresolved_namesakes"]["sites"].as_array().unwrap();
    let withheld_site = sites
        .iter()
        .find(|site| site["source_file"] == "secrets/keys.rs")
        .unwrap_or_else(|| {
            panic!(
                "no unresolved site in secrets/keys.rs among {} sites",
                sites.len()
            )
        });
    assert_eq!(
        withheld_site["receiver"],
        "",
        "site keys: {:?}",
        keys_of(withheld_site)
    );
    assert_eq!(
        withheld_site["withheld"],
        "secret_path",
        "site keys: {:?}",
        keys_of(withheld_site)
    );
    let plain = sites
        .iter()
        .find(|site| site["source_file"] == "src/recv.rs")
        .unwrap_or_else(|| panic!("no unresolved site in src/recv.rs: {impact}"));
    assert!(
        plain["receiver"].as_str().unwrap().contains(RECEIVER_TOKEN),
        "{plain}"
    );
    assert!(plain.get("withheld").is_none(), "{plain}");
    for answer in [
        &impact,
        &json(&root, &["ask", "--evidence", "resolve with"]),
        &json(&root, &["explore", "resolve_with"]),
    ] {
        assert!(
            !answer.to_string().contains(SECRET_RECEIVER_TOKEN),
            "secret receiver text reached the answer at {:?}",
            token_paths(answer, &[SECRET_RECEIVER_TOKEN])
        );
    }
}

/// The doc and the constant name the same keys.
#[test]
fn the_host_integration_doc_lists_every_content_bearing_key() {
    let doc = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/devmap/HOST_INTEGRATION.md"),
    )
    .expect("HOST_INTEGRATION.md is readable");
    let section = doc
        .split("## Content-bearing JSON keys")
        .nth(1)
        .expect("the section is published")
        .split("\n## ")
        .next()
        .unwrap();
    for key in CONTENT_BEARING_KEYS {
        assert!(
            section.contains(&format!("| `{key}` |")),
            "{key} is in CONTENT_BEARING_KEYS but not in the doc table"
        );
    }
    let rows = section.lines().filter(|l| l.starts_with("| `")).count();
    assert_eq!(
        rows,
        CONTENT_BEARING_KEYS.len(),
        "doc rows and constant differ"
    );
}

#[test]
fn a_secret_path_preview_withholds_was_and_an_ordinary_one_does_not() {
    let root = fixture();

    let secret_preview = json_with_stdin(
        &root,
        &["preview", "--file", "secrets/vault.go", "--content", "-"],
        "package secrets\n\nfunc OpenVault(newArg int) string {\n\treturn \"ok\"\n}\n",
    );
    let symbols = secret_preview["symbols"].as_array().unwrap();
    assert!(
        !symbols.is_empty(),
        "expected symbol delta; secret preview keys: {:?}",
        keys_of(&secret_preview)
    );
    let sym = &symbols[0];
    assert_eq!(
        sym["file_path"],
        "secrets/vault.go",
        "symbol keys: {:?}",
        keys_of(sym)
    );
    assert!(
        sym.get("was").is_none(),
        "secret preview must withhold on-disk `was`; symbol keys: {:?}",
        keys_of(sym)
    );
    assert_eq!(
        sym["withheld"],
        "secret_path",
        "symbol keys: {:?}",
        keys_of(sym)
    );
    assert!(
        !secret_preview.to_string().contains(SECRET_TOKEN),
        "secret text reached preview answer at {:?}",
        token_paths(&secret_preview, &[SECRET_TOKEN])
    );

    let plain_preview = json_with_stdin(
        &root,
        &["preview", "--file", "src/lib.rs", "--content", "-"],
        "pub fn compute(renamed: u32) -> u32 {\n    renamed\n}\n",
    );
    let plain_symbols = plain_preview["symbols"].as_array().unwrap();
    assert!(
        !plain_symbols.is_empty(),
        "expected symbol delta: {plain_preview}"
    );
    let plain_sym = &plain_symbols[0];
    assert_eq!(plain_sym["file_path"], "src/lib.rs", "{plain_sym}");
    assert!(
        plain_sym["was"]
            .as_str()
            .is_some_and(|w| w.contains(SIGNATURE_TOKEN)),
        "ordinary preview should retain `was`: {plain_sym}"
    );
    assert!(
        plain_sym.get("withheld").is_none(),
        "ordinary preview must not carry withheld: {plain_sym}"
    );
}

#[test]
fn status_publishes_content_bearing_keys_and_path_keys() {
    let root = fixture();
    let status = json(&root, &["status"]);
    assert_eq!(status["host_contract_version"], 2, "{status}");
    let published_content: Vec<&str> = status["content_bearing_keys"]
        .as_array()
        .expect("content_bearing_keys array in status")
        .iter()
        .map(|v| v.as_str().expect("string key"))
        .collect();
    assert_eq!(published_content, CONTENT_BEARING_KEYS);
    assert!(published_content.contains(&"was"));

    let published_paths: Vec<&str> = status["path_keys"]
        .as_array()
        .expect("path_keys array in status")
        .iter()
        .map(|v| v.as_str().expect("string key"))
        .collect();
    assert_eq!(published_paths, PATH_KEYS);
    assert!(published_paths.contains(&"file_path"));
}

#[test]
fn status_publishes_content_bearing_and_path_keys_for_indexed_and_unindexed_repos() {
    let indexed = fixture();
    let unindexed =
        std::env::temp_dir().join(format!("devmap-status-unindexed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&unindexed);
    std::fs::create_dir_all(&unindexed).unwrap();

    for (label, root) in [("indexed", &indexed), ("unindexed", &unindexed)] {
        let status = json(root, &["status"]);
        let got_content: Vec<&str> = status["content_bearing_keys"]
            .as_array()
            .unwrap_or_else(|| panic!("{label} status missing content_bearing_keys: {status}"))
            .iter()
            .map(|v| v.as_str().expect("string content_bearing_keys entry"))
            .collect();
        let got_paths: Vec<&str> = status["path_keys"]
            .as_array()
            .unwrap_or_else(|| panic!("{label} status missing path_keys: {status}"))
            .iter()
            .map(|v| v.as_str().expect("string path_keys entry"))
            .collect();
        assert_eq!(
            got_content, CONTENT_BEARING_KEYS,
            "{label} status content_bearing_keys drifted"
        );
        assert_eq!(got_paths, PATH_KEYS, "{label} status path_keys drifted");
    }

    let _ = std::fs::remove_dir_all(&indexed);
    let _ = std::fs::remove_dir_all(&unindexed);
}
