//! Token and credential redaction for logs, error messages, and persisted state.

/// Redacted replacement sentinel.
pub const REDACTED: &str = "[REDACTED]";

/// Known GitHub personal access / OAuth / installation token prefixes.
const GITHUB_TOKEN_PREFIXES: &[&str] = &["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];

/// Redacts explicit secrets and common GitHub/Authorization token patterns from `input`.
pub fn redact_text(input: &str, explicit_secrets: &[&str]) -> String {
    let mut out = input.to_string();

    // 1. Replace any explicitly supplied secret values (longest first to avoid partial leaks).
    let mut sorted: Vec<&str> = explicit_secrets
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for secret in sorted {
        out = out.replace(secret, REDACTED);
    }

    // 2. Redact Authorization-style header values: "Bearer <tok>" / "token <tok>".
    out = redact_auth_scheme(&out, "Bearer ");
    out = redact_auth_scheme(&out, "bearer ");
    out = redact_auth_scheme(&out, "token ");
    out = redact_auth_scheme(&out, "Token ");

    // 3. Redact known GitHub token prefixes followed by token characters.
    for prefix in GITHUB_TOKEN_PREFIXES {
        out = redact_prefixed_tokens(&out, prefix);
    }

    out
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '=')
}

fn redact_auth_scheme(input: &str, scheme: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(scheme) {
        result.push_str(&rest[..idx]);
        result.push_str(scheme);
        let after = &rest[idx + scheme.len()..];
        let tok_len = after
            .char_indices()
            .take_while(|&(_, c)| is_token_char(c))
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        if tok_len > 0 {
            result.push_str(REDACTED);
            rest = &after[tok_len..];
        } else {
            rest = after;
        }
    }
    result.push_str(rest);
    result
}

fn redact_prefixed_tokens(input: &str, prefix: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(prefix) {
        result.push_str(&rest[..idx]);
        let after = &rest[idx + prefix.len()..];
        let tok_len = after
            .char_indices()
            .take_while(|&(_, c)| is_token_char(c))
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        if tok_len >= 4 {
            result.push_str(REDACTED);
            rest = &after[tok_len..];
        } else {
            result.push_str(prefix);
            rest = after;
        }
    }
    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_explicit_and_pattern_tokens() {
        let secret = "super-secret-value-12345";
        let raw = format!(
            "Authorization: Bearer {secret} failed with ghp_abcdef1234567890 and github_pat_11AAbbCC_xyz987"
        );
        let cleaned = redact_text(&raw, &[secret]);
        assert!(!cleaned.contains(secret));
        assert!(!cleaned.contains("ghp_abcdef1234567890"));
        assert!(!cleaned.contains("github_pat_11AAbbCC_xyz987"));
        assert!(cleaned.contains(REDACTED));
    }
}
