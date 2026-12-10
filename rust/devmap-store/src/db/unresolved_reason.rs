//! Static reason templates for the unresolved-call ledger (schema v31).
//!
//! `devmap-resolve` formats per-site diagnostic prose such as:
//! `"no resolution ladder rung matched \"foo\" in src/bar.ts family JsTs"`
//! Embedding `source_file` and `callee_name` in every reason string defeated
//! `unresolved_texts` interning (231k unique strings on GitPulse).
//!
//! In schema v31, `unresolved_texts` stores compact static templates with
//! `{{file}}` and `{{callee}}` placeholders, and the `generation_unresolved`
//! view expands them via:
//! `replace(replace(r.text, '{{file}}', p.path), '{{callee}}', u.callee_name)`.
//!
//! Both `db/write.rs` (new writes) and `db/migrate.rs` (v30 -> v31 migration)
//! call into this module so fresh and migrated stores produce identical
//! template rows and byte-for-byte identical rendered `reason` text.

use std::borrow::Cow;
#[cfg(any(feature = "parse", test))]
use std::fmt::Write as _;

/// Placeholder for `paths.path` (`source_file`) inside a templatized reason.
#[cfg(any(feature = "parse", test))]
pub(crate) const FILE_PLACEHOLDER: &str = "{{file}}";
/// Placeholder for `unresolved_rows.callee_name` inside a templatized reason.
#[cfg(any(feature = "parse", test))]
pub(crate) const CALLEE_PLACEHOLDER: &str = "{{callee}}";

/// True when `s` is non-empty, contains only printable ASCII excluding `"` and
/// `\`, and contains neither placeholder delimiter (`{{`).
///
/// For any such string, Rust's `{s:?}` is guaranteed to be `"{s}"`, and its
/// debug-escaped form inside `Unresolved { reason: ... }` is guaranteed to be
/// `\"{s}\"`, so SQLite's literal `replace(...)` reconstructs the exact
/// original formatted string.
#[inline]
fn is_plain_ascii_template_arg(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| (0x20..=0x7e).contains(&b) && b != b'"' && b != b'\\')
        && !s.contains("{{")
}

/// Write the canonical template for a raw `Resolution::Unresolved { reason }`
/// string into `out` (after clearing `out`).
///
/// The output is the full `Unresolved { reason: "..." }` form stored in
/// `unresolved_texts.text`, with `source_file` and `callee_name` replaced by
/// `{{file}}` and `{{callee}}` when the pattern matches safely.
#[cfg(any(feature = "parse", test))]
pub(crate) fn write_canonical_unresolved_reason(
    reason: &str,
    source_file: &str,
    callee_name: &str,
    out: &mut String,
) {
    out.clear();
    if is_plain_ascii_template_arg(source_file)
        && is_plain_ascii_template_arg(callee_name)
        && !reason.contains("{{")
    {
        if let Some(rest) = reason.strip_prefix("no resolution ladder rung matched \"") {
            if let Some(after_callee) = rest
                .strip_prefix(callee_name)
                .and_then(|s| s.strip_prefix("\" in "))
            {
                if let Some(after_file) = after_callee
                    .strip_prefix(source_file)
                    .and_then(|s| s.strip_prefix(" family "))
                {
                    if is_plain_ascii_template_arg(after_file) {
                        out.push_str(
                            "Unresolved { reason: \"no resolution ladder rung matched \\\"{{callee}}\\\" in {{file}} family ",
                        );
                        out.push_str(after_file);
                        out.push_str("\" }");
                        return;
                    }
                }
            }
        } else if let Some(rest) = reason.strip_prefix("no resolution rung matched ") {
            if let Some((kind, after_kind)) = rest.split_once(" reference \"") {
                if is_plain_ascii_template_arg(kind) {
                    if let Some(after_callee) = after_kind
                        .strip_prefix(callee_name)
                        .and_then(|s| s.strip_prefix("\" in "))
                    {
                        if let Some(after_file) = after_callee
                            .strip_prefix(source_file)
                            .and_then(|s| s.strip_prefix(" family "))
                        {
                            if is_plain_ascii_template_arg(after_file) {
                                out.push_str("Unresolved { reason: \"no resolution rung matched ");
                                out.push_str(kind);
                                out.push_str(" reference \\\"{{callee}}\\\" in {{file}} family ");
                                out.push_str(after_file);
                                out.push_str("\" }");
                                return;
                            }
                        }
                    }
                }
            }
        } else if let Some(rest) = reason.strip_prefix("relative import \"") {
            if let Some(after_callee) = rest
                .strip_prefix(callee_name)
                .and_then(|s| s.strip_prefix("\" in "))
            {
                if after_callee
                    .strip_prefix(source_file)
                    .is_some_and(|s| s == " resolved to no indexed file")
                {
                    out.push_str(
                        "Unresolved { reason: \"relative import \\\"{{callee}}\\\" in {{file}} resolved to no indexed file\" }",
                    );
                    return;
                }
            }
        } else if let Some(prefix) = ["route middleware \"", "route handler \""]
            .into_iter()
            .find(|p| reason.starts_with(p))
        {
            if let Some(after_callee) = reason[prefix.len()..]
                .strip_prefix(callee_name)
                .and_then(|s| s.strip_prefix("\" in "))
            {
                if let Some(after_file) = after_callee
                    .strip_prefix(source_file)
                    .and_then(|s| s.strip_prefix(' '))
                {
                    let mut templated = String::with_capacity(reason.len());
                    templated.push_str(prefix);
                    templated.push_str(CALLEE_PLACEHOLDER);
                    templated.push_str("\" in ");
                    templated.push_str(FILE_PLACEHOLDER);
                    templated.push(' ');
                    templated.push_str(after_file);
                    let _ = write!(out, "Unresolved {{ reason: {templated:?} }}");
                    return;
                }
            }
        }
    }
    let _ = write!(out, "Unresolved {{ reason: {reason:?} }}");
}

/// Write the canonical template for any [`devmap_resolve::model::Resolution`]
/// into `out` (after clearing `out`).
#[cfg(feature = "parse")]
pub(crate) fn write_canonical_resolution(
    resolution: &devmap_resolve::model::Resolution,
    source_file: &str,
    callee_name: &str,
    out: &mut String,
) {
    match resolution {
        devmap_resolve::model::Resolution::Unresolved { reason } => {
            write_canonical_unresolved_reason(reason, source_file, callee_name, out);
        }
        other => {
            out.clear();
            let _ = write!(out, "{other:?}");
        }
    }
}

/// Templatize an already-formatted `unresolved_texts.text` value during the
/// v30 -> v31 migration.
///
/// Unrecognized legacy strings (including non-`Unresolved { ... }` strings or
/// arbitrary test prose like `"no candidate"`) are returned verbatim as
/// `Cow::Borrowed` so migration never loses or alters them.
pub(crate) fn templatize_formatted_reason<'a>(
    formatted: &'a str,
    source_file: &str,
    callee_name: &str,
) -> Cow<'a, str> {
    if !is_plain_ascii_template_arg(source_file)
        || !is_plain_ascii_template_arg(callee_name)
        || formatted.contains("{{")
    {
        return Cow::Borrowed(formatted);
    }
    let Some(inner) = formatted
        .strip_prefix("Unresolved { reason: \"")
        .and_then(|s| s.strip_suffix("\" }"))
    else {
        return Cow::Borrowed(formatted);
    };

    if let Some(rest) = inner.strip_prefix("no resolution ladder rung matched \\\"") {
        if let Some(after_callee) = rest
            .strip_prefix(callee_name)
            .and_then(|s| s.strip_prefix("\\\" in "))
        {
            if let Some(after_file) = after_callee
                .strip_prefix(source_file)
                .and_then(|s| s.strip_prefix(" family "))
            {
                if is_plain_ascii_template_arg(after_file) {
                    return Cow::Owned(format!(
                        "Unresolved {{ reason: \"no resolution ladder rung matched \\\"{{{{callee}}}}\\\" in {{{{file}}}} family {after_file}\" }}"
                    ));
                }
            }
        }
    } else if let Some(rest) = inner.strip_prefix("no resolution rung matched ") {
        if let Some((kind, after_kind)) = rest.split_once(" reference \\\"") {
            if is_plain_ascii_template_arg(kind) {
                if let Some(after_callee) = after_kind
                    .strip_prefix(callee_name)
                    .and_then(|s| s.strip_prefix("\\\" in "))
                {
                    if let Some(after_file) = after_callee
                        .strip_prefix(source_file)
                        .and_then(|s| s.strip_prefix(" family "))
                    {
                        if is_plain_ascii_template_arg(after_file) {
                            return Cow::Owned(format!(
                                "Unresolved {{ reason: \"no resolution rung matched {kind} reference \\\"{{{{callee}}}}\\\" in {{{{file}}}} family {after_file}\" }}"
                            ));
                        }
                    }
                }
            }
        }
    } else if let Some(rest) = inner.strip_prefix("relative import \\\"") {
        if let Some(after_callee) = rest
            .strip_prefix(callee_name)
            .and_then(|s| s.strip_prefix("\\\" in "))
        {
            if after_callee
                .strip_prefix(source_file)
                .is_some_and(|s| s == " resolved to no indexed file")
            {
                return Cow::Borrowed(
                    "Unresolved { reason: \"relative import \\\"{{callee}}\\\" in {{file}} resolved to no indexed file\" }",
                );
            }
        }
    } else if let Some(prefix) = ["route middleware \\\"", "route handler \\\""]
        .into_iter()
        .find(|p| inner.starts_with(p))
    {
        if let Some(after_callee) = inner[prefix.len()..]
            .strip_prefix(callee_name)
            .and_then(|s| s.strip_prefix("\\\" in "))
        {
            if let Some(after_file) = after_callee
                .strip_prefix(source_file)
                .and_then(|s| s.strip_prefix(' '))
            {
                return Cow::Owned(format!(
                    "Unresolved {{ reason: \"{prefix}{{{{callee}}}}\\\" in {{{{file}}}} {after_file}\" }}"
                ));
            }
        }
    }

    Cow::Borrowed(formatted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand(template: &str, file: &str, callee: &str) -> String {
        template
            .replace(FILE_PLACEHOLDER, file)
            .replace(CALLEE_PLACEHOLDER, callee)
    }

    #[test]
    fn canonical_templates_round_trip_identically_to_debug_format() {
        let cases = [
            (
                "src/app.ts",
                "fetchUser",
                "no resolution ladder rung matched \"fetchUser\" in src/app.ts family JsTs",
            ),
            (
                "src/types.ts",
                "UserConfig",
                "no resolution rung matched Type reference \"UserConfig\" in src/types.ts family JsTs",
            ),
            (
                "src/Main.java",
                "T",
                "no resolution rung matched Type reference \"T\" in src/Main.java family Java: possibly a type parameter",
            ),
            (
                "src/index.ts",
                "./missing",
                "relative import \"./missing\" in src/index.ts resolved to no indexed file",
            ),
            (
                "src/routes.ts",
                "authMiddleware",
                "route middleware \"authMiddleware\" in src/routes.ts comes from external module \"express\"",
            ),
            (
                "src/routes.ts",
                "handleLogin",
                "route handler \"handleLogin\" in src/routes.ts bound to none of 3 same-family candidates",
            ),
            (
                "src/weird\"file.ts",
                "foo",
                "no resolution ladder rung matched \"foo\" in src/weird\"file.ts family JsTs",
            ),
            ("src/a.py", "bar", "no candidate"),
        ];

        let mut scratch = String::new();
        for (file, callee, raw_reason) in cases {
            let expected = format!("Unresolved {{ reason: {raw_reason:?} }}");
            write_canonical_unresolved_reason(raw_reason, file, callee, &mut scratch);
            assert_eq!(
                expand(&scratch, file, callee),
                expected,
                "write_canonical_unresolved_reason failed round-trip for {raw_reason:?}"
            );
            let migrated = templatize_formatted_reason(&expected, file, callee);
            assert_eq!(
                migrated.as_ref(),
                scratch.as_str(),
                "migration and writer templates diverged for {raw_reason:?}"
            );
            assert_eq!(
                expand(&migrated, file, callee),
                expected,
                "templatize_formatted_reason failed round-trip for {raw_reason:?}"
            );
        }
    }

    #[test]
    fn unrecognized_legacy_strings_pass_through_verbatim() {
        for legacy in [
            "no candidate",
            "Unresolved { reason: \"custom legacy text\" }",
            "SomeOtherVariant(42)",
        ] {
            let out = templatize_formatted_reason(legacy, "a.py", "foo");
            assert_eq!(out.as_ref(), legacy);
        }
    }
}
