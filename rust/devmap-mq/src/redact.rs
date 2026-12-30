//! Credential and secret redaction helpers for `devmap-mq`.
//!
//! Every log line, diagnostic message, subprocess output, error message, and
//! persisted queue state field passes through [`redact`] so tokens (GitHub PATs,
//! Bearer headers, API keys) never leak to stdout, stderr, or `.devmap/mq/`.

/// Redact all recognized credentials and secret assignments in `text` via `dc-redact`.
pub fn redact(text: &str) -> String {
    dc_redact::redact_secrets(text)
}

/// Redact `text` and also scrub an explicit known token value if provided.
pub fn redact_with_token(text: &str, token: Option<&str>) -> String {
    let scrubbed = match token {
        Some(secret) if !secret.is_empty() => text.replace(secret, "[REDACTED]"),
        _ => text.to_string(),
    };
    dc_redact::redact_secrets(&scrubbed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_github_tokens_and_bearer_headers() {
        let sample = "Authorization: Bearer ghp_1234567890abcdef1234567890abcdef1234 failed";
        let out = redact(sample);
        assert!(
            !out.contains("ghp_1234567890abcdef1234567890abcdef1234"),
            "GitHub PAT must be redacted: {out}"
        );
    }

    #[test]
    fn redacts_explicit_custom_token_value() {
        let sample = "remote rejected token=my-ephemeral-test-secret-xyz";
        let out = redact_with_token(sample, Some("my-ephemeral-test-secret-xyz"));
        assert!(!out.contains("my-ephemeral-test-secret-xyz"));
        assert!(out.contains("[REDACTED]"));
    }
}
