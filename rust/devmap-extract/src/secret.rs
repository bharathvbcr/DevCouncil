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

use crate::model::{
    Extraction, JsObjectPart, ReferenceKind, StructuralProperty, StructuralShapeFact,
    StructuralValueExpr, WiringKind,
};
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

/// How one file's values are kept: by whether its path is a secret one, and by
/// the language its expressions are written in.
struct Rule<'a> {
    secret: bool,
    language: &'a str,
}

impl Rule<'_> {
    /// A string literal's value, or a text made from one.
    fn value(&self, value: &mut String) {
        if let Cow::Owned(kept) = kept_literal_value(self.secret, value) {
            *value = kept;
        } else if self.secret && value != WITHHELD_LITERAL_VALUE {
            *value = WITHHELD_LITERAL_VALUE.to_string();
        }
    }

    /// An expression kept as the source wrote it: the rule holds inside its
    /// string literals, and what is outside them is structure.
    fn expression(&self, text: &mut String) {
        let kept = if self.secret {
            withhold_string_contents(self.language, text)
        } else {
            redact_string_contents(self.language, text)
        };
        if let Cow::Owned(kept) = kept {
            *text = kept;
        }
    }

    /// A path the code is wired by (an import, a route, an embedded file), or
    /// the key of an object, by which code names its member. It is structure
    /// even in a secret file, and loses only a credential shape.
    fn path(&self, text: &mut String) {
        if dc_redact::contains_secret(text) {
            *text = dc_redact::redact_secrets(text);
        }
    }
}

impl Rule<'_> {
    fn object_part(&self, part: &mut JsObjectPart) {
        match part {
            JsObjectPart::Inline(name)
            | JsObjectPart::Opaque(name)
            | JsObjectPart::Spread(name) => {
                self.path(name);
            }
            JsObjectPart::Forward { key, value } => {
                self.path(key);
                self.path(value);
            }
            JsObjectPart::Unknown => {}
        }
    }

    fn property(&self, property: &mut StructuralProperty) {
        match property {
            StructuralProperty::Inline { key } | StructuralProperty::Opaque { key } => {
                self.path(key);
            }
            StructuralProperty::Call { key, callee: other }
            | StructuralProperty::Forward { key, value: other } => {
                self.path(key);
                self.path(other);
            }
            StructuralProperty::Member { key, base, member } => {
                [key, base, member].into_iter().for_each(|t| self.path(t));
            }
            StructuralProperty::Nested { key, properties } => {
                self.path(key);
                properties.iter_mut().for_each(|p| self.property(p));
            }
            StructuralProperty::Spread { expr } => self.path(expr),
            StructuralProperty::Unknown => {}
        }
    }

    fn shape_value(&self, value: &mut StructuralValueExpr) {
        match value {
            StructuralValueExpr::Call(name) | StructuralValueExpr::Ident(name) => self.path(name),
            StructuralValueExpr::DestructuredCall {
                callee: base,
                member,
            }
            | StructuralValueExpr::Member { base, member } => {
                self.path(base);
                self.path(member);
            }
            StructuralValueExpr::Object(properties) => {
                properties.iter_mut().for_each(|p| self.property(p));
            }
            StructuralValueExpr::Opaque => {}
        }
    }

    fn shape(&self, shape: &mut StructuralShapeFact) {
        match shape {
            StructuralShapeFact::Factory {
                name,
                start_byte: _,
                return_type,
                properties,
                local_inits,
            } => {
                self.path(name);
                return_type.iter_mut().for_each(|t| self.expression(t));
                properties.iter_mut().for_each(|p| self.property(p));
                for local in local_inits {
                    self.path(&mut local.name);
                    self.shape_value(&mut local.init);
                }
            }
            StructuralShapeFact::TypeAlias {
                name,
                start_byte: _,
                members,
            } => {
                self.path(name);
                members.iter_mut().for_each(|t| self.path(t));
            }
            StructuralShapeFact::ContextProvider {
                context_name,
                start_byte: _,
                value,
            } => {
                self.path(context_name);
                self.shape_value(value);
            }
            StructuralShapeFact::ContextType {
                context_name,
                start_byte: _,
                type_name,
            } => {
                self.path(context_name);
                self.path(type_name);
            }
        }
    }

    /// [`Self::shape`] and [`Self::object_part`] over the stored form, where every
    /// text is one of those names.
    fn names_json(&self, value: &mut serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(_) => apply_text(value, |t| self.path(t)),
            serde_json::Value::Array(items) => items
                .iter_mut()
                .fold(false, |changed, item| self.names_json(item) | changed),
            serde_json::Value::Object(fields) => {
                fields.iter_mut().fold(false, |changed, (key, item)| {
                    let here = if key == "return_type" {
                        apply_text(item, |t| self.expression(t))
                    } else {
                        self.names_json(item)
                    };
                    here | changed
                })
            }
            _ => false,
        }
    }
}

/// Replaces the credential values an extraction carries.
///
/// Every string literal, and every text made from one, passes through
/// [`literal_value_for`]. An expression kept as source text follows the same
/// rule inside its string literals. The references made
/// from string text — a selector string, an identifier-shaped literal read as
/// a runtime entry name — have the literal as their `name`, so they follow
/// it: dropped from a secret file, and dropped elsewhere when the name carries
/// a credential shape (an AWS key id is identifier-shaped). A secret file also
/// loses its docstrings, which are its own prose. Symbols, spans, calls and
/// the other references are kept: they say where code is, not what a
/// credential is.
///
/// Every field is named here on purpose, without `..`: a new one does not
/// compile until it is decided whether it can carry a value.
pub fn withhold_secret_values(extraction: &mut Extraction) {
    let Extraction {
        file_path,
        language,
        symbols,
        imports,
        calls,
        references,
        diagnostics,
        routes,
        rust_implicit_calls,
        rust_try_conversions,
        local_bindings,
        literals,
        dynamic_dispatch,
        process_invocations,
        go_binary_hints,
        embedded_assets,
        http_client_calls,
        exports,
        wiring,
        kotlin_fn_facts,
        kotlin_call_type_args,
        cpp_call_type_args,
        svelte_store_payloads,
        swift_type_aliases,
        jvm_decls,
        js_objects,
        structural_shapes,
        // The file's own text, which no durable copy keeps.
        source_code: _,
        // Names, types, spans and flags.
        content_hash: _,
        engine: _,
        parse_outcome: _,
        go_package: _,
        jvm_package: _,
        scope_receivers: _,
        kotlin_lambda_spans: _,
        cpp_template_fn_facts: _,
        go_build_constrained: _,
        go_interface_methods: _,
        go_method_params: _,
        go_member_names: _,
        go_facts: _,
        scope_locals: _,
        rust_inline_modules: _,
        rust_scope_facts: _,
        rust_deref_targets: _,
        rust_blanket_impl_params: _,
        package_scopes: _,
        local_extents: _,
        decl_gaps: _,
        recovered_decl_ranges: _,
        tu_private_statics: _,
        java_facts: _,
        cpp_usings: _,
        cpp_namespace_scopes: _,
        cpp_using_extracted: _,
        csharp_usings: _,
        csharp_namespace_scopes: _,
        csharp_using_extracted: _,
        py_facts: _,
        csharp_project_root: _,
        php_uses: _,
        php_namespace_scopes: _,
        clone_blocks: _,
    } = extraction;
    let rule = Rule {
        secret: is_secret_path(file_path),
        language: language.as_str(),
    };
    for literal in literals {
        rule.value(&mut literal.value);
    }
    // An HTTP client call's URL is a string literal the file writes, and can
    // carry a credential (`?password=`, `user:pass@host`).
    for site in http_client_calls {
        rule.value(&mut site.url);
    }
    for hint in go_binary_hints {
        rule.value(&mut hint.value);
    }
    for site in process_invocations {
        site.command_literal.iter_mut().for_each(|t| rule.value(t));
        site.command_expr
            .iter_mut()
            .for_each(|t| rule.expression(t));
    }
    for call in calls
        .iter_mut()
        .chain(rust_implicit_calls)
        .chain(rust_try_conversions)
    {
        call.receiver_expr
            .iter_mut()
            .for_each(|t| rule.expression(t));
    }
    for binding in local_bindings {
        let texts = [
            &mut binding.initializer,
            &mut binding.declared_type,
            &mut binding.element_of,
        ];
        for text in texts.into_iter().flatten() {
            rule.expression(text);
        }
        if let Some((callee, _)) = &mut binding.lambda_param_of {
            rule.expression(callee);
        }
    }
    for middleware in routes
        .iter_mut()
        .flat_map(|route| route.middleware.iter_mut().flatten())
    {
        rule.expression(&mut middleware.expression);
    }
    for route in routes {
        rule.path(&mut route.path_pattern);
    }
    for import in imports {
        rule.path(&mut import.raw_import);
        rule.path(&mut import.module_specifier);
    }
    for export in exports {
        export
            .module_specifier
            .iter_mut()
            .for_each(|t| rule.path(t));
    }
    for asset in embedded_assets {
        rule.path(&mut asset.asset_path);
    }
    for object in js_objects {
        rule.path(&mut object.name);
        object.alias_of.iter_mut().for_each(|t| rule.path(t));
        object.parts.iter_mut().for_each(|p| rule.object_part(p));
    }
    structural_shapes.iter_mut().for_each(|s| rule.shape(s));
    // A decorator is kept as its whole line. Other details are the index's own
    // words about names and paths.
    for note in wiring {
        if note.kind == WiringKind::FrameworkDecorator {
            rule.expression(&mut note.details);
        } else {
            rule.path(&mut note.details);
        }
    }
    // A type can be written with a string literal type, or a literal argument.
    let types = kotlin_call_type_args
        .iter_mut()
        .flat_map(|args| &mut args.type_args)
        .chain(
            cpp_call_type_args
                .iter_mut()
                .flat_map(|args| &mut args.type_args),
        )
        .chain(
            kotlin_fn_facts
                .iter_mut()
                .flat_map(|fact| fact.lambda_param_types.iter_mut().flatten()),
        )
        .chain(
            svelte_store_payloads
                .iter_mut()
                .map(|payload| &mut payload.payload_type),
        )
        .chain(
            swift_type_aliases
                .iter_mut()
                .filter_map(|alias| alias.target.as_mut()),
        )
        .chain(
            jvm_decls
                .iter_mut()
                .filter_map(|decl| decl.alias_target.as_mut()),
        );
    for text in types {
        rule.expression(text);
    }
    for message in diagnostics {
        rule.path(message);
    }
    for site in dynamic_dispatch {
        site.receiver.iter_mut().for_each(|t| rule.expression(t));
        // The prefix of a method this file declares is a name the index holds
        // anyway. Without its prefix the site stays, as one that can call
        // anything.
        let keep = site.name_prefix.as_deref().is_none_or(|prefix| {
            !dc_redact::contains_secret(prefix)
                && (!rule.secret
                    || prefix.is_empty()
                    || symbols.iter().any(|s| s.name.starts_with(prefix)))
        });
        if !keep {
            site.name_prefix = None;
            site.name_is_literal = false;
        }
    }
    references.retain(|reference| {
        !matches!(
            reference.kind,
            ReferenceKind::EntryName | ReferenceKind::Selector
        ) || !(rule.secret || dc_redact::contains_secret(&reference.name))
    });
    for reference in references {
        reference
            .receiver_expr
            .iter_mut()
            .for_each(|t| rule.expression(t));
    }
    for symbol in symbols {
        if rule.secret {
            symbol.docstring = None;
        }
        let texts = [&mut symbol.signature, &mut symbol.return_type];
        for text in texts.into_iter().flatten() {
            rule.expression(text);
        }
    }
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

/// Applies `rule` to the text at `field` of `row`. Returns whether it changed.
fn apply_json(row: &mut serde_json::Value, field: &str, rule: impl FnOnce(&mut String)) -> bool {
    row.get_mut(field)
        .is_some_and(|value| apply_text(value, rule))
}

/// Applies `rule` to `value` if it is a text. Returns whether it changed.
fn apply_text(value: &mut serde_json::Value, rule: impl FnOnce(&mut String)) -> bool {
    let serde_json::Value::String(text) = value else {
        return false;
    };
    let before = text.clone();
    rule(text);
    *text != before
}

/// [`withhold_secret_values`] for a secret file's payload as stored JSON.
///
/// For the store's own scrub of payload rows written before values were
/// withheld. Those rows may come from an older payload schema this build
/// cannot deserialize into an [`Extraction`], so the same rules are applied
/// to the JSON itself — a test holds the two forms to one output.
/// Returns whether anything changed. A file that is not a secret path is left
/// untouched: its literals' credential shapes are redacted when the file is
/// next extracted, and at query time until then.
pub fn withhold_secret_values_json(path: &str, payload: &mut serde_json::Value) -> bool {
    if !is_secret_path(path) {
        return false;
    }
    let language = payload
        .get("language")
        .and_then(|language| language.as_str())
        .unwrap_or_default()
        .to_string();
    let rule = Rule {
        secret: true,
        language: &language,
    };
    let mut changed = false;
    for (name, field) in [
        ("literals", "value"),
        ("http_client_calls", "url"),
        ("go_binary_hints", "value"),
        ("process_invocations", "command_literal"),
    ] {
        for row in rows(payload, name) {
            changed |= apply_json(row, field, |t| rule.value(t));
        }
    }
    for (name, field) in [
        ("process_invocations", "command_expr"),
        ("calls", "receiver_expr"),
        ("rust_implicit_calls", "receiver_expr"),
        ("rust_try_conversions", "receiver_expr"),
        ("references", "receiver_expr"),
        ("local_bindings", "initializer"),
        ("local_bindings", "declared_type"),
        ("local_bindings", "element_of"),
        ("dynamic_dispatch", "receiver"),
        ("symbols", "signature"),
        ("symbols", "return_type"),
        ("svelte_store_payloads", "payload_type"),
        ("swift_type_aliases", "target"),
        ("jvm_decls", "alias_target"),
    ] {
        for row in rows(payload, name) {
            changed |= apply_json(row, field, |t| rule.expression(t));
        }
    }
    for (name, field) in [
        ("routes", "path_pattern"),
        ("imports", "raw_import"),
        ("imports", "module_specifier"),
        ("exports", "module_specifier"),
        ("embedded_assets", "asset_path"),
    ] {
        for row in rows(payload, name) {
            changed |= apply_json(row, field, |t| rule.path(t));
        }
    }
    for route in rows(payload, "routes") {
        for middleware in rows(route, "middleware") {
            changed |= apply_json(middleware, "expression", |t| rule.expression(t));
        }
    }
    for binding in rows(payload, "local_bindings") {
        if let Some(callee) = rows(binding, "lambda_param_of").next() {
            changed |= apply_text(callee, |t| rule.expression(t));
        }
    }
    for name in ["js_objects", "structural_shapes"] {
        for row in rows(payload, name) {
            changed |= rule.names_json(row);
        }
    }
    for note in rows(payload, "wiring") {
        let decorator =
            note.get("kind").and_then(|kind| kind.as_str()) == Some("FrameworkDecorator");
        changed |= apply_json(note, "details", |t| {
            if decorator {
                rule.expression(t);
            } else {
                rule.path(t);
            }
        });
    }
    for message in rows(payload, "diagnostics") {
        changed |= apply_text(message, |t| rule.path(t));
    }
    for (name, field) in [
        ("kotlin_call_type_args", "type_args"),
        ("cpp_call_type_args", "type_args"),
        ("kotlin_fn_facts", "lambda_param_types"),
    ] {
        for row in rows(payload, name) {
            for text in rows(row, field) {
                changed |= apply_text(text, |t| rule.expression(t));
            }
        }
    }
    let names: Vec<String> = rows(payload, "symbols")
        .filter_map(|symbol| symbol.get("name")?.as_str().map(str::to_string))
        .collect();
    for site in rows(payload, "dynamic_dispatch") {
        let keep = site
            .get("name_prefix")
            .and_then(|prefix| prefix.as_str())
            .is_none_or(|prefix| {
                !dc_redact::contains_secret(prefix)
                    && (prefix.is_empty() || names.iter().any(|name| name.starts_with(prefix)))
            });
        if let (false, Some(site)) = (keep, site.as_object_mut()) {
            site.remove("name_prefix");
            site.remove("name_is_literal");
            changed = true;
        }
    }
    for symbol in rows(payload, "symbols") {
        if let Some(docstring) = symbol.get_mut("docstring").filter(|d| !d.is_null()) {
            *docstring = serde_json::Value::Null;
            changed = true;
        }
    }
    if let Some(references) = payload.get_mut("references").and_then(|v| v.as_array_mut()) {
        let before = references.len();
        references.retain(|reference| {
            !matches!(
                reference.get("kind").and_then(|kind| kind.as_str()),
                Some("EntryName" | "Selector")
            )
        });
        changed |= references.len() != before;
    }
    changed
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
        withhold_secret_values(&mut raw);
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
        withhold_secret_values(&mut raw);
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
                    withhold_secret_values(&mut raw);
                    let raw = serde_json::to_value(&raw).unwrap();
                    assert_eq!(scrubbed, raw, "{path}: {source}");
                }
            }
        }
        assert!(found.is_empty(), "{}", found.join("\n"));
    }

    /// The key of an object names its member, in a secret file too, but a key
    /// that has a credential shape is redacted.
    #[test]
    fn an_object_key_is_a_name_unless_it_is_shaped_like_a_credential() {
        let written = "function g() { return { '~': f(), h: { '~': k } }; }\nexport const o = { '~': g, i: { '~': 1 } };\nuse({ '~': g });";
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
        withhold_secret_values(&mut raw);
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
