//! `Authorization` header redaction that fails closed.

/// What stands in for a credential.
pub const REDACTED: &str = "[REDACTED]";

/// Schemes whose name is kept. A first word that is not one of these may be
/// the secret itself (a bare token, a vendor scheme), so nothing of it is.
pub const KNOWN_SCHEMES: [&str; 5] = ["basic", "bearer", "digest", "oauth", "apikey"];

/// Keeps a known scheme's name and drops everything after it.
///
/// A blank value stays blank. An unknown scheme, a value with no scheme and a
/// known scheme with no credentials all become [`REDACTED`] whole.
pub fn redact_authorization(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    if let Some((scheme, rest)) = value.split_once(char::is_whitespace) {
        if !rest.trim().is_empty() && KNOWN_SCHEMES.iter().any(|k| scheme.eq_ignore_ascii_case(k)) {
            return format!("{scheme} {REDACTED}");
        }
    }
    REDACTED.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_after_the_scheme_survives() {
        for v in [
            "Bearer SECRET",
            "  bEaReR\tSECRET  ",
            "Bearer\u{a0}SECRET",
            "Digest username=\"SECRET\"\r\nX: SECRET",
            "SECRET",
            "SECRET SECRET",
            "Bearer:SECRET x",
            "Bearer,SECRET",
            "Authorization: Bearer SECRET",
            "Ｂｅａｒｅｒ SECRET",
        ] {
            let got = redact_authorization(v);
            assert!(!got.contains("SECRET"), "{v:?} -> {got:?}");
            assert!(got.ends_with(REDACTED), "{v:?} -> {got:?}");
        }
        assert_eq!(redact_authorization("\t \u{3000}\n"), "");
    }
}
