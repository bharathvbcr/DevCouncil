//! What the index keeps of a file whose contents are credentials.
//!
//! DevCouncil's write gate refuses every path in `policy.SecretPathPatterns`,
//! and its read gate refuses to show their bytes, because a value that enters
//! a model's context cannot be redacted afterwards. The index used to be a way
//! round both: `devmap literals AKIA` returned the key from `credentials/`, and
//! `devmap ask --evidence` printed `secrets/` source verbatim, and both values
//! sat at rest in the store, which is copied between worktrees.
//!
//! A secret file is still indexed — its symbols, calls and edges are structure,
//! and a caller asking where `load_prod_database_password` lives deserves the
//! answer — but every *value* it writes is replaced here, once, before the
//! extraction reaches the cache, the store or any query. Readers that show
//! source text from disk ask [`is_secret_path`] themselves and mark what they
//! withheld with [`WITHHELD_SECRET_PATH`].

use std::borrow::Cow;

use crate::model::Extraction;
use crate::quoted::{redact_string_contents, withhold_string_contents};

/// The `withheld` marker a query answer carries for an item whose value or
/// source span was not shown because its file is a secret path.
pub const WITHHELD_SECRET_PATH: &str = "secret_path";

/// What a string literal in a secret file is stored and reported as.
///
/// A constant rather than a dropped row, so `devmap literals` can still say
/// that a secret file writes a literal at that line, and nothing about what.
pub const WITHHELD_LITERAL_VALUE: &str = "<withheld: secret_path>";

/// Whether `path` is one of `policy.SecretPathPatterns`. See
/// [`dc_glob::is_secret_path`], which owns the list and its Go parity check.
pub fn is_secret_path(path: &str) -> bool {
    dc_glob::is_secret_path(path)
}

/// The text the index may keep, or show, for a string literal `value` written
/// in `path`.
///
/// A secret file's literal is [`WITHHELD_LITERAL_VALUE`], whatever it says.
/// Anywhere else a literal keeps its text unless it carries a credential shape
/// `dc-redact` recognises — an AWS key id in `config/settings.py` is as much a
/// credential as one under `credentials/` — and then it keeps that shape's
/// identifying prefix and length and nothing more, the rendering every secret
/// gate in the harness reports. One owner, asked by the extractor before a
/// value is stored and by `literals` before one is shown, so a store written
/// before this rule answers the same way a fresh one does.
pub fn literal_value_for<'a>(path: &str, value: &'a str) -> Cow<'a, str> {
    kept_literal_value(is_secret_path(path), value)
}

/// [`literal_value_for`] with the path already classified, so a file's
/// literals ask about its path once rather than once each.
fn kept_literal_value(secret: bool, value: &str) -> Cow<'_, str> {
    if secret {
        Cow::Borrowed(WITHHELD_LITERAL_VALUE)
    } else if dc_redact::contains_secret(value) {
        Cow::Owned(dc_redact::redact_secrets(value))
    } else {
        Cow::Borrowed(value)
    }
}

/// What a text of an extraction is, which decides how much of it is kept.
enum Text {
    /// Which file this is about, or a fixed word of the index. Kept.
    Identity,
    /// A string literal's value, or a text made from one.
    Value,
    /// A path the code is wired by, the key of an object, or the index's own
    /// words. It is structure even in a secret file, and loses only a
    /// credential shape.
    Path,
    /// What code is called, or why it counts as used. It is kept like a path,
    /// unless it is written as an expression with a string literal in it: a
    /// computed method name, a decorator's line.
    Name,
    /// Text kept as the source wrote it. The rule holds inside its string
    /// literals, and what is outside them is structure.
    Source,
}

/// What the text at `field` is, somewhere under the extraction's `list`.
///
/// Whatever is not named here is [`Text::Source`], the strictest kind that
/// still leaves an identifier as it is. So a field added later, at any depth,
/// is withheld until it is listed as something else.
fn kind_of(list: &str, field: &str) -> Text {
    match (list, field) {
        (_, "file_path" | "language" | "content_hash" | "declaration_hash" | "kind") => {
            Text::Identity
        }
        ("literals" | "go_binary_hints", "value")
        | ("http_client_calls", "url")
        | (_, "command_literal" | "docstring") => Text::Value,
        // Why a file was not read, in the index's own words.
        ("engine" | "parse_outcome" | "diagnostics", _) => Text::Path,
        ("js_objects", _) => Text::Path,
        ("structural_shapes", field) if field != "return_type" => Text::Path,
        (_, "raw_import" | "module_specifier" | "path_pattern" | "asset_path") => Text::Path,
        ("wiring", "details") => Text::Name,
        // A symbol's name is written in many fields and joined on across them,
        // so all of them follow one rule.
        (_, "symbol" | "scope" | "scope_locals" | "owner") => Text::Name,
        (_, field)
            if ["name", "names", "_symbol", "qname"]
                .iter()
                .any(|end| field.ends_with(end)) =>
        {
            Text::Name
        }
        _ => Text::Source,
    }
}

/// How one file's texts are kept: by whether its path is a secret one, and by
/// the language its expressions are written in.
struct Rule<'a> {
    secret: bool,
    path: &'a str,
    language: &'a str,
}

/// Whether `text` has a credential shape that is not a long name made of words.
///
/// Some shapes are a short prefix and a length, which a name can meet:
/// `r8_receiver_with_import_of_same_named_class_in_same_file`. A random token
/// of that length has a digit or a capital letter in it.
fn holds_credential(text: &str) -> bool {
    if !dc_redact::contains_secret(text) {
        return false;
    }
    let part_of_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut rest = String::with_capacity(text.len());
    for run in text.split_inclusive(|c| !part_of_name(c)) {
        let name = run.trim_end_matches(|c| !part_of_name(c));
        let words = name
            .bytes()
            .skip(3)
            .all(|b| b.is_ascii_lowercase() || b == b'_');
        if words && dc_redact::contains_secret(name) {
            rest.push('x');
            rest.push_str(&run[name.len()..]);
        } else {
            rest.push_str(run);
        }
    }
    dc_redact::contains_secret(&rest)
}

impl Rule<'_> {
    /// What is kept of `text`, or `None` for all of it.
    fn kept(&self, kind: Text, text: &str) -> Option<String> {
        // A qualified name starts with the file's path, which can hold a quote.
        if let (Text::Name, Some(name)) = (&kind, text.strip_prefix(self.path)) {
            if !name.is_empty() && !self.path.is_empty() {
                let kept = self.kept(Text::Name, name)?;
                return Some(format!("{}{kept}", self.path));
            }
        }
        let kind = match kind {
            Text::Name if text.contains(['(', '[']) && text.contains(['"', '\'', '`']) => {
                Text::Source
            }
            kind => kind,
        };
        let kept = match kind {
            Text::Identity => return None,
            Text::Value => kept_literal_value(self.secret, text),
            Text::Source if self.secret => withhold_string_contents(self.language, text),
            Text::Source => redact_string_contents(self.language, text),
            Text::Name | Text::Path => Cow::Borrowed(text),
        };
        let kept = if holds_credential(&kept) {
            Cow::Owned(dc_redact::redact_secrets(&kept))
        } else {
            kept
        };
        (kept != text).then(|| kept.into_owned())
    }

    /// Applies the rule to every text under `value`. Returns whether one changed.
    fn texts(&self, list: &str, field: &str, value: &mut serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(text) => {
                let kept = self.kept(kind_of(list, field), text);
                kept.map(|kept| *text = kept).is_some()
            }
            serde_json::Value::Array(items) => items.iter_mut().fold(false, |changed, item| {
                self.texts(list, field, item) | changed
            }),
            serde_json::Value::Object(fields) => {
                fields.iter_mut().fold(false, |changed, (key, item)| {
                    let list = if list.is_empty() { key.as_str() } else { list };
                    self.texts(list, key, item) | changed
                })
            }
            _ => false,
        }
    }

    /// Applies the rule to an extraction as stored. Returns whether it changed.
    ///
    /// The references made from string text (a selector string, an
    /// identifier-shaped literal read as a runtime entry name) have the literal
    /// as their `name`, so they follow it: dropped from a secret file, and
    /// dropped elsewhere when the name carries a credential shape. A secret file
    /// also loses its docstrings, which are its own prose.
    fn extraction(&self, payload: &mut serde_json::Value) -> bool {
        let mut changed = false;
        // A decorator's line is source text whether or not it quotes something.
        for note in rows(payload, "wiring") {
            if note.get("kind").and_then(|kind| kind.as_str()) != Some("FrameworkDecorator") {
                continue;
            }
            if let Some(serde_json::Value::String(line)) = note.get_mut("details") {
                if let Some(kept) = self.kept(Text::Source, line) {
                    *line = kept;
                    changed = true;
                }
            }
        }
        if let Some(references) = payload.get_mut("references").and_then(|v| v.as_array_mut()) {
            let before = references.len();
            references.retain(|reference| {
                let text = |field| reference.get(field).and_then(|value| value.as_str());
                !matches!(text("kind"), Some("EntryName" | "Selector"))
                    || !(self.secret || text("name").is_some_and(dc_redact::contains_secret))
            });
            changed |= references.len() != before;
        }
        let names: Vec<String> = rows(payload, "symbols")
            .filter_map(|symbol| symbol.get("name")?.as_str().map(str::to_string))
            .collect();
        for site in rows(payload, "dynamic_dispatch") {
            // The prefix of a method this file declares is a name the index
            // holds anyway. Without its prefix the site stays, as one that can
            // call anything.
            let keep = site
                .get("name_prefix")
                .and_then(|prefix| prefix.as_str())
                .is_none_or(|prefix| {
                    !dc_redact::contains_secret(prefix)
                        && (!self.secret
                            || prefix.is_empty()
                            || names.iter().any(|name| name.starts_with(prefix)))
                });
            if let (false, Some(site)) = (keep, site.as_object_mut()) {
                site.remove("name_prefix");
                site.remove("name_is_literal");
                changed = true;
            }
        }
        if self.secret {
            for symbol in rows(payload, "symbols") {
                if let Some(docstring) = symbol.get_mut("docstring").filter(|d| !d.is_null()) {
                    *docstring = serde_json::Value::Null;
                    changed = true;
                }
            }
        }
        self.texts("", "", payload) | changed
    }
}

/// Replaces the credential values an extraction carries.
///
/// Every text in it is decided by [`kind_of`], over the extraction as it is
/// stored, so no field can be forgotten. Symbols, spans, calls and references
/// are kept: they say where code is, not what a credential is.
///
/// `source` is the file's text where the caller has it. Without a credential
/// shape in the source or in a literal, an ordinary file has nothing to redact,
/// and only that is checked.
pub fn withhold_secret_values(extraction: &mut Extraction, source: Option<&str>) {
    let secret = is_secret_path(&extraction.file_path);
    let shaped = || {
        // No credential is as short as most lines are.
        let holds = |line: &str| line.len() >= 8 && dc_redact::contains_secret(line);
        source.is_some_and(|source| source.lines().any(holds))
            || extraction
                .literals
                .iter()
                .any(|literal| dc_redact::contains_secret(&literal.value))
    };
    if !secret && !shaped() {
        return;
    }
    // The file's own text, which no durable copy keeps.
    let source_code = extraction.source_code.take();
    let (path, language) = (extraction.file_path.clone(), extraction.language.clone());
    let rule = Rule {
        secret,
        path: &path,
        language: &language,
    };
    let mut stored = serde_json::to_value(&*extraction).expect("an extraction is stored as JSON");
    if rule.extraction(&mut stored) {
        let before = std::mem::replace(
            extraction,
            serde_json::from_value(stored).expect("an extraction is read back from JSON"),
        );
        // The one field that is only kept in memory. No symbol is dropped.
        for (symbol, before) in extraction.symbols.iter_mut().zip(before.symbols) {
            symbol.declaration_hash = before.declaration_hash;
        }
    }
    extraction.source_code = source_code;
}

/// The rows of `payload` under `name`, or none.
fn rows<'a>(
    payload: &'a mut serde_json::Value,
    name: &str,
) -> impl Iterator<Item = &'a mut serde_json::Value> {
    payload
        .get_mut(name)
        .and_then(|rows| rows.as_array_mut())
        .into_iter()
        .flatten()
}

/// [`withhold_secret_values`] for a secret file's payload as stored JSON.
///
/// For the store's own scrub of payload rows written before values were
/// withheld, which may come from an older payload schema this build cannot
/// deserialize into an [`Extraction`]. Returns whether anything changed. A file
/// that is not a secret path is left untouched: its literals' credential shapes
/// are redacted when the file is next extracted, and at query time until then.
pub fn withhold_secret_values_json(path: &str, payload: &mut serde_json::Value) -> bool {
    if !is_secret_path(path) {
        return false;
    }
    let language = payload
        .get("language")
        .and_then(|language| language.as_str())
        .unwrap_or_default()
        .to_string();
    Rule {
        secret: true,
        path,
        language: &language,
    }
    .extraction(payload)
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;
    use crate::model::ReferenceKind;

    /// Values in the shapes the audit planted: an AWS key id, a GitHub token,
    /// a Slack bot token, and a bare password no vendor shape describes.
    const PLANTED: &[&str] = &[
        "AKIAIOSFODNN7EXAMPLQ",
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "xoxb-123456789012-abcdefghijkl",
        "hunter2",
    ];

    const SOURCE: &str = r#"AWS_KEY = "AKIAIOSFODNN7EXAMPLQ"
GH_TOKEN = "ghp_abcdefghijklmnopqrstuvwxyz0123456789"


def load_prod_database_password():
    """The production password is hunter2."""
    return "hunter2"


def slack():
    return "xoxb-123456789012-abcdefghijkl"
"#;

    fn carries_planted(text: &str) -> Option<&'static str> {
        PLANTED.iter().copied().find(|value| text.contains(value))
    }

    #[test]
    fn a_secret_file_is_indexed_with_every_value_withheld() {
        for path in [
            "secrets/db.py",
            "credentials/aws.py",
            "deploy/secrets/db.py",
        ] {
            let extraction = crate::extract_file(path, SOURCE);
            assert!(
                extraction
                    .symbols
                    .iter()
                    .any(|symbol| symbol.name == "load_prod_database_password"),
                "{path}: the structure is still indexed"
            );
            assert!(!extraction.literals.is_empty(), "{path}: sites are kept");
            for literal in &extraction.literals {
                assert_eq!(literal.value, WITHHELD_LITERAL_VALUE, "{path}");
            }
            assert!(extraction.symbols.iter().all(|s| s.docstring.is_none()));
            assert!(!extraction.references.iter().any(|reference| matches!(
                reference.kind,
                ReferenceKind::EntryName | ReferenceKind::Selector
            )));
            let mut durable = extraction.for_durable_store();
            durable.source_code = None;
            let stored = serde_json::to_string(&durable).unwrap();
            assert_eq!(carries_planted(&stored), None, "{path}: {stored}");
        }
    }

    #[test]
    fn an_ordinary_file_keeps_its_literals_but_not_credential_shapes() {
        let extraction = crate::extract_file("config/settings.py", SOURCE);
        let values: Vec<&str> = extraction
            .literals
            .iter()
            .map(|l| l.value.as_str())
            .collect();
        assert!(
            values.contains(&"hunter2"),
            "a plain string is kept: {values:?}"
        );
        let mut durable = extraction.for_durable_store();
        durable.source_code = None;
        let stored = serde_json::to_string(&durable).unwrap();
        for shaped in &PLANTED[..3] {
            assert!(!stored.contains(shaped), "{shaped} survived: {stored}");
        }
        assert!(
            values
                .iter()
                .any(|value| value.starts_with("AKIA") && value.contains("chars")),
            "the redaction keeps the identifying prefix: {values:?}"
        );
    }

    /// An extraction that never passed through `extract_file` — a cache row
    /// written before values were withheld — is withheld on its way to disk.
    #[test]
    fn a_durable_copy_is_withheld_whatever_produced_the_extraction() {
        let mut raw = crate::extract_file("src/db.py", SOURCE);
        raw.file_path = "secrets/db.py".to_string();
        assert!(raw.literals.iter().any(|l| l.value == "hunter2"));
        let durable = raw.for_durable_store();
        assert!(durable
            .literals
            .iter()
            .all(|l| l.value == WITHHELD_LITERAL_VALUE));
    }

    /// The JSON form the store's scrub applies to old payload rows says what
    /// the struct form says, for every field either one touches.
    #[test]
    fn the_json_scrub_agrees_with_the_struct_scrub() {
        let mut raw = crate::extract_file("src/db.py", SOURCE);
        raw.file_path = "secrets/db.py".to_string();
        // A stored payload never carries the source text.
        raw.source_code = None;
        let mut json = serde_json::to_value(&raw).unwrap();
        assert!(withhold_secret_values_json(&raw.file_path, &mut json));
        assert!(
            !withhold_secret_values_json(&raw.file_path, &mut json),
            "idempotent"
        );
        withhold_secret_values(&mut raw, None);
        let structured = serde_json::to_value(&raw).unwrap();
        let empty = serde_json::Value::Array(Vec::new());
        for field in ["literals", "symbols", "references"] {
            assert_eq!(
                json.get(field).unwrap_or(&empty),
                structured.get(field).unwrap_or(&empty),
                "{field}"
            );
        }
        assert_eq!(carries_planted(&json.to_string()), None);

        let mut ordinary = serde_json::to_value(crate::extract_file("src/db.py", SOURCE)).unwrap();
        assert!(!withhold_secret_values_json("src/db.py", &mut ordinary));
    }

    /// The literal rule holds for expressions kept as source text.
    #[test]
    fn expression_text_follows_the_literal_rule() {
        let source = r#"
pub fn show() {
    println!("{}", connect("hunter2").status);
    let host = "hunter2".to_string().len();
    let plain = pool.first.status;
    println!("{}", pool.second.status);
}
"#;
        let mut raw = crate::extract_file("src/db.rs", source);
        let holds = |extraction: &Extraction| {
            extraction
                .references
                .iter()
                .filter_map(|r| r.receiver_expr.as_deref())
                .any(|receiver| receiver.contains("hunter2"))
        };
        assert!(holds(&raw), "premise: the macro read keeps its receiver");
        raw.file_path = "secrets/db.rs".to_string();
        raw.source_code = None;
        let mut json = serde_json::to_value(&raw).unwrap();
        assert!(withhold_secret_values_json(&raw.file_path, &mut json));
        assert!(!withhold_secret_values_json(&raw.file_path, &mut json));
        withhold_secret_values(&mut raw, None);
        let structured = serde_json::to_value(&raw).unwrap();
        for field in ["calls", "references", "local_bindings"] {
            assert_eq!(json.get(field), structured.get(field), "{field}");
        }
        assert_eq!(carries_planted(&json.to_string()), None);
        assert!(
            raw.references
                .iter()
                .any(|r| r.receiver_expr.as_deref() == Some("pool.second")),
            "a receiver that quotes nothing is structure and stays"
        );

        let shaped = source.replace("hunter2", PLANTED[0]);
        let mut ordinary = crate::extract_file("src/db.rs", &shaped).for_durable_store();
        ordinary.source_code = None;
        let stored = serde_json::to_string(&ordinary).unwrap();
        assert!(
            !stored.contains(PLANTED[0]),
            "a credential shape is redacted"
        );
    }

    /// Every place in `value` whose text holds `needle`, as `path = text`.
    fn holding(value: &serde_json::Value, at: &str, needle: &str, found: &mut Vec<String>) {
        match value {
            serde_json::Value::String(text) if text.contains(needle) => {
                found.push(format!("{at} = {text}"));
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    holding(item, &format!("{at}[]"), needle, found);
                }
            }
            serde_json::Value::Object(fields) => {
                for (key, item) in fields {
                    if key.contains(needle) {
                        found.push(format!("{at} key {key}"));
                    }
                    holding(item, &format!("{at}.{key}"), needle, found);
                }
            }
            _ => {}
        }
    }

    /// Ways to write a string where the index keeps more than the literal row.
    /// `~` stands for the value.
    const WRITTEN: &[(&str, &str)] = &[
        ("java", "class C { void f() { var a = open(\"~\").run(); new K(\"~\").go(); g(open(\"~\").size); } }"),
        ("java", "class C { @Named(\"~\") String k = \"~\"; String s = open(\"~\").text(); }"),
        ("kt", "fun f(x: String = \"~\") { val a = open(\"~\").run(); m[\"~\"].go(); open(\"\"\"~\"\"\").run() }"),
        ("cs", "class C { [Named(\"~\")] void F(string x = \"~\") { var a = Open(\"~\").Run(); m[@\"~\"].Go(); new K($\"{x}~\").Go(); } }"),
        ("php", "<?php function f($x = '~') { $a = open('~')->run(); $m[\"~\"]->go(); K::of('~')->go(); }"),
        ("rb", "def f(x = '~')\n  a = open('~').run(1)\n  m[:k]['~'].go(1)\n  open(%q(~)).run(1)\n  send('~')\nend\n"),
        ("swift", "func f(x: String = \"~\") { let a = open(\"~\").run(); m[\"~\"]!.go(); open(#\"~\"#).run() }"),
        ("lua", "function f() local a = open('~'):run() m['~']:go() open([[~]]):run() end"),
        ("dart", "void f({String x = '~'}) { var a = open('~').run(); m['~'].go(); }"),
        ("scala", "object O { def f(x: String = \"~\") = { new K(\"~\").run(); m(\"~\").go() } }"),
        ("py", "def f(o, x='~'):\n    a = open('~').run()\n    o['~'].go()\n    getattr(o, '~')()\n    b = f'{o}~'.strip()\n    return open('~').size\n"),
        ("py", "class K:\n    kind: str = '~'\n    def g(self):\n        return getattr(self, '~')()\nT = {'~': 1}\n"),
        ("py", "import subprocess\n@mark('~')\ndef f():\n    subprocess.run(['~', 'x'])\n    subprocess.run('~')\n"),
        ("ts", "export function f(x = '~') { const a = open('~').run(); m['~'].go(); return open(`~`).size; }"),
        ("ts", "type T = '~' | 'b'; export function f(x: '~'): '~' { const y: '~' = '~'; return y; }"),
        ("ts", "app.get('/x', auth('~'), (req, res) => {}); fetch('https://h.example/?k=~');"),
        ("ts", "export const o = { k: '~', f: open('~').run }; export const p = open('~').make();"),
        ("js", "const cp = require('child_process'); cp.execSync('~'); cp.spawn('~', []); open('~').run();"),
        ("rs", "fn f() { let a = open(\"~\").run(); m[\"~\"].go(); println!(\"{}\", open(\"~\").size); \"~\".len(); }"),
        ("rs", "fn f() { let b = K::new(\"~\").run(); vec![open(r#\"~\"#).size]; Command::new(\"~\").spawn(); }"),
        ("go", "package p\nconst K = \"~\"\nfunc f() { a := open(\"~\").Run(); m[\"~\"].Go(); exec.Command(\"~\").Run(); open(`~`).Go(); _ = a }"),
        ("cpp", "void f(const char* x = \"~\") { auto a = open(\"~\").run(); m[\"~\"].go(); open(R\"(~)\").run(); }"),
        ("c", "#define K \"~\"\nvoid f(void) { open(\"~\")->run(1); }"),
        ("py", "@app.route('/x', key='~')\ndef f():\n    return 1\n"),
        ("cs", "class C { void F() { Open(@\"C:\\\", \"~\").Run(); } }"),
        ("ts", "function f() { open(/\"/, '~').run(); open(/* don't */ \"it's ~\").run(); }"),
        ("ts", "export * from './x'; export const s: Writable<'~'> = writable<'~'>('~');"),
        ("svelte", "<script lang=\"ts\">\nimport { writable } from 'svelte/store';\nconst s = writable<'~' | 'b'>('~');\nlet a = open('~').run();\n</script>\n<p>{$s}</p>\n"),
        ("cpp", "void f() { g<'x'>(\"~\"); auto a = h<K>(\"~\").run(); }"),
        ("kt", "typealias T = K\nfun g() { listOf<K>(open(\"~\")).map { it.run(\"~\") } }"),
        ("php", "<?php function f() { open(<<<EOT\n~\nEOT)->run(); }"),
        ("rb", "def f\n  open(<<~EOS\n    ~\n  EOS\n  ).run(1)\nend\n"),
        ("kt", "fun f() { with(open(\"~\")) { run() }; open(\"~\").apply { go() }; open(\"~\").let { it.run() } }"),
        ("ts", "open('~').create({ run() {}, get: () => 1 }); reg(open('~'), { go() {} });"),
        ("ts", "class K { [open('~').id]() {} }"),
        ("py", "@reg.a['~']\ndef f(x=Depends(open('~'))):\n    return x\n"),
        ("rs", "fn f() { let v = json!({ \"body\": r#\"{\"password\":\"moon.~\"}\"#, \"b\": r\"C:\\\", \"c\": \"~.x\" }); }"),
        ("rs", "fn f() { emit!({ r#\"a \"k.~(1)\" b\"# => 1 }); }"),
        ("ts", "function f(/* ~ */ x: number, // ~\n y: string) { open(/* ~ */ x).run(); }"),
        ("py", "def f(x,  # ~\n      y):\n    return open(x,  # ~\n      y).run()\n"),
        ("rs", "fn f(x: u8 /* ~ */) { open(x /* ~ */).run(); }"),
        ("ts", "class K { @dec() [open('~').id]() { this.x(); } }"),
        ("py", "@app.get(x)  # ~\ndef f():\n    return g()\n"),
        ("py", "import pytest\n@pytest.fixture\ndef one():\n    return open('~')\n@pytest.mark.parametrize('one', ['~'])\ndef test_one(one):\n    return one.x\n"),
        ("nix", "{ f }: (f ''~'').y z\n"),
        ("mk", "deploy: TOKEN = ~\n\techo ~\n"),
        ("hs", "f = open \"~\" 1 -- ~\n"),
        ("sh", "f() { K='~' run \"~\"; }\n"),
    ];

    /// No text of a secret file's string literals is left anywhere in its
    /// extraction, and no credential shape in an ordinary file's. The whole
    /// document is searched, so a field added later is covered.
    #[test]
    fn no_field_keeps_what_a_string_literal_says() {
        let plain = ["zebra", "moon", "417"].join("-");
        let named = ["zebra", "moon", "417"].join("_");
        let shaped = PLANTED[0];
        let mut found = Vec::new();
        for (extension, written) in WRITTEN {
            for (path, value) in [
                (format!("secrets/a.{extension}"), plain.as_str()),
                (format!("secrets/a.{extension}"), named.as_str()),
                (format!("src/a.{extension}"), shaped),
            ] {
                let source = written.replace('~', value);
                let mut kept = crate::extract_file(&path, &source).for_durable_store();
                kept.source_code = None;
                let json = serde_json::to_value(&kept).unwrap();
                holding(&json, &path, value, &mut found);

                // The JSON form, over the extraction as it was before the rule.
                let mut raw = crate::extract_file_unfiltered(
                    &path,
                    &source,
                    std::time::Duration::from_secs(30),
                );
                raw.source_code = None;
                let mut scrubbed = serde_json::to_value(&raw).unwrap();
                if withhold_secret_values_json(&path, &mut scrubbed) {
                    assert!(!withhold_secret_values_json(&path, &mut scrubbed), "{path}");
                    withhold_secret_values(&mut raw, None);
                    let raw = serde_json::to_value(&raw).unwrap();
                    assert_eq!(scrubbed, raw, "{path}: {source}");
                }
            }
        }
        assert!(found.is_empty(), "{}", found.join("\n"));
    }

    /// A symbol is named alike in every field that names it, whatever its name or
    /// its file's path is made of, so a caller still finds its symbol.
    #[test]
    fn a_symbol_keeps_one_name_in_every_field() {
        let (mut checked, mut pytest) = (0, 0);
        for (extension, written) in WRITTEN {
            let source = written.replace('~', PLANTED[0]);
            for directory in ["secrets/it's (a) \"b", "secrets/a b", "src/it's"] {
                let path = format!("{directory}/a.{extension}");
                let limit = std::time::Duration::from_secs(30);
                let raw = crate::extract_file_unfiltered(&path, &source, limit);
                let kept = crate::extract_file(&path, &source);
                let known = |extraction: &Extraction, name: &str| {
                    extraction.symbols.iter().any(|s| s.qualified_name == name)
                };
                let callers = raw.calls.iter().zip(&kept.calls);
                let callers = callers.map(|(a, b)| (&a.caller_symbol, &b.caller_symbol));
                let parents = raw.symbols.iter().zip(&kept.symbols);
                for (a, b) in
                    callers.chain(parents.map(|(a, b)| (&a.parent_symbol, &b.parent_symbol)))
                {
                    if let (Some(a), Some(b)) = (a, b) {
                        assert_eq!(known(&raw, a), known(&kept, b), "{path}: {a} => {b}");
                        checked += usize::from(known(&raw, a));
                    }
                }
                for (a, b) in raw.wiring.iter().zip(&kept.wiring) {
                    let (a, b) = (&a.target_symbol, &b.target_symbol);
                    assert_eq!(known(&raw, a), known(&kept, b), "{path}: {a} => {b}");
                }
                let facts = |extraction: &Extraction| -> Vec<String> {
                    let facts = extraction.py_facts.iter().flat_map(|facts| {
                        let fixtures = facts.pytest_fixtures.iter().map(|f| &f.function_qname);
                        let cases = facts.pytest_parametrize.iter().map(|p| &p.target_qname);
                        let returns = facts.return_shapes.iter().map(|r| &r.function_qname);
                        fixtures.chain(cases).chain(returns)
                    });
                    facts.cloned().collect()
                };
                for (a, b) in facts(&raw).iter().zip(&facts(&kept)) {
                    assert_eq!(known(&raw, a), known(&kept, b), "{path}: {a} => {b}");
                    pytest += usize::from(known(&raw, a));
                }
                let hashes = |extraction: &Extraction| -> Vec<_> {
                    extraction
                        .symbols
                        .iter()
                        .map(|s| s.declaration_hash)
                        .collect()
                };
                assert_eq!(hashes(&raw), hashes(&kept), "{path}");
                assert_eq!(raw.symbols.len(), kept.symbols.len());
            }
        }
        assert!(checked > 100 && pytest > 5, "{checked} {pytest}");
    }

    /// A long name can have the length and the prefix of a token.
    #[test]
    fn a_name_made_of_words_is_not_a_credential() {
        let name = "r8_receiver_with_import_of_same_named_class_in_same_file";
        assert!(dc_redact::contains_secret(name), "premise");
        let source = format!(
            "const K: &str = \"{}\";\nfn {name}() {{ open(K).run(); }}\nfn g() {{ {name}(); }}\n",
            PLANTED[1]
        );
        let kept = crate::extract_file("src/a.rs", &source);
        assert!(kept.symbols.iter().any(|s| s.name == name));
        assert!(kept.calls.iter().any(|c| c.callee_name == name));
        let caller = format!("src/a.rs::{name}");
        assert!(kept
            .calls
            .iter()
            .any(|c| c.caller_symbol.as_deref() == Some(&caller)));

        let token = ["r8", "_", "Q7xK2mNp4RsTuVw3Yz8Ab5Cd9Ef1Gh6Jk0LmN"].concat();
        assert!(holds_credential(&token) && holds_credential(&format!("{name} {token}")));
    }

    /// The key of an object names its member, in a secret file too, but a key
    /// that has a credential shape is redacted.
    #[test]
    fn an_object_key_is_a_name_unless_it_is_shaped_like_a_credential() {
        let written = "function g() { return { '~': f(), h: { '~': k } }; }\nexport const o = { '~': g, i: { '~': 1 } };\nuse({ '~': g });\nconst m = await import('~');";
        for path in ["secrets/a.ts", "src/a.ts"] {
            let source = written.replace('~', PLANTED[0]);
            let mut kept = crate::extract_file(path, &source);
            kept.source_code = None;
            let mut found = Vec::new();
            holding(
                &serde_json::to_value(&kept).unwrap(),
                path,
                PLANTED[0],
                &mut found,
            );
            assert!(found.is_empty(), "{}", found.join("\n"));
        }
        let kept = crate::extract_file("secrets/a.ts", &written.replace('~', "a-key"));
        assert!(serde_json::to_string(&kept.js_objects)
            .unwrap()
            .contains("a-key"));
    }

    /// A value the length bound cuts in half has lost its shape, and is
    /// withheld for having been cut.
    #[test]
    fn a_cut_expression_keeps_no_part_of_the_literal_it_ends_in() {
        let head = &PLANTED[1][..12];
        for pad in 0..70 {
            let source = format!(
                "class C {{ void f() {{ open({}, \"{}\").run(); }} }}",
                "x".repeat(pad + 1),
                PLANTED[1]
            );
            let mut kept = crate::extract_file("src/a.java", &source);
            kept.source_code = None;
            let mut found = Vec::new();
            holding(&serde_json::to_value(&kept).unwrap(), "", head, &mut found);
            assert!(found.is_empty(), "{found:?}");
        }
    }

    /// A made-up password, assembled at run time so that no credential-shaped
    /// literal is committed. It avoids the words `dc-redact` reads as a
    /// placeholder, so an ordinary file's URL is redacted for its shape.
    fn url_password() -> String {
        ["q7", "Rw", "zK", "39", "vL", "tB", "x4", "Hn"].concat()
    }

    /// A client that writes `password` as a query value and as URL userinfo.
    fn url_source(password: &str) -> String {
        let user_info = ["svc", ":", password, "@"].concat();
        let query = ["pass", "word=", password].concat();
        format!(
            "export async function load() {{\n  await fetch('/api/items?{query}');\n  await fetch('https://{user_info}db.internal/api/items');\n}}\n"
        )
    }

    /// An HTTP client call's URL is a value the file writes: a secret file's
    /// is withheld, and a credential shape in any file's is redacted, in the
    /// extraction, its durable copy and the store's JSON scrub alike.
    #[test]
    fn http_client_call_urls_are_withheld_like_literals() {
        let password = url_password();
        let source = url_source(&password);

        let secret = crate::extract_file("secrets/client.ts", &source);
        assert_eq!(
            secret.http_client_calls.len(),
            2,
            "the call sites are still indexed"
        );
        for site in &secret.http_client_calls {
            assert_eq!(site.url, WITHHELD_LITERAL_VALUE);
        }
        let mut durable = secret.for_durable_store();
        durable.source_code = None;
        let stored = serde_json::to_string(&durable).unwrap();
        assert!(!stored.contains(&password), "{stored}");

        // A payload written before URLs were withheld.
        let mut raw = crate::extract_file("src/client.ts", &source);
        raw.file_path = "secrets/client.ts".to_string();
        raw.source_code = None;
        for site in &mut raw.http_client_calls {
            site.url = format!("/api/items?key={password}");
        }
        let mut json = serde_json::to_value(&raw).unwrap();
        assert!(withhold_secret_values_json(&raw.file_path, &mut json));
        assert!(!withhold_secret_values_json(&raw.file_path, &mut json));
        withhold_secret_values(&mut raw, None);
        assert_eq!(
            json["http_client_calls"],
            serde_json::to_value(&raw).unwrap()["http_client_calls"]
        );
        assert!(!json.to_string().contains(&password), "{json}");

        let ordinary = crate::extract_file("src/client.ts", &source);
        let urls: Vec<&str> = ordinary
            .http_client_calls
            .iter()
            .map(|site| site.url.as_str())
            .collect();
        assert_eq!(urls.len(), 2, "{urls:?}");
        assert!(!urls.iter().any(|url| url.contains(&password)), "{urls:?}");
        assert!(
            urls.iter().any(|url| url.starts_with("/api/items?")),
            "the route path is kept: {urls:?}"
        );

        let plain = crate::extract_file("src/client.ts", "fetch('/api/items?page=2');\n");
        assert_eq!(plain.http_client_calls[0].url, "/api/items?page=2");
    }

    #[test]
    fn an_ordinary_file_redacts_single_line_and_escaped_pem_literals() {
        let ec_head = concat!("-----BEGIN EC PRIVATE", " KEY-----");
        let ec_end = concat!("-----END EC PRIVATE", " KEY-----");
        let rsa_head = concat!("-----BEGIN RSA PRIVATE", " KEY-----");
        let rsa_end = concat!("-----END RSA PRIVATE", " KEY-----");
        let body1 = "MHcCAQEEISecretInlinePemBody0123456789abcdef==";
        let body2 = "MIIEowIBAAKCAQEASecretEscapedPemBody987654321==";
        let src = format!(
            "INLINE_KEY = \"{ec_head} {body1} {ec_end}\"\nESCAPED_KEY = \"{rsa_head}\\n{body2}\\n{rsa_end}\\n\"\nPLAIN = \"not-a-secret\"\n"
        );
        let extraction = crate::extract_file("config/settings.py", &src);
        let mut durable = extraction.for_durable_store();
        durable.source_code = None;
        let stored = serde_json::to_string(&durable).unwrap();
        for leaked in [body1, body2, ec_end, rsa_end] {
            assert!(!stored.contains(leaked), "leaked {leaked} in {stored}");
        }
        assert!(
            extraction
                .literals
                .iter()
                .any(|l| l.value == "not-a-secret"),
            "ordinary literal should remain intact: {:?}",
            extraction.literals
        );
    }
}
