//! Regression suite for shadow-decoded (URL percent-encoded and JSON
//! Unicode-escaped) secrets and the seven vendor token families:
//! HashiCorp Vault, PlanetScale, Doppler, Mailgun, Twilio, Discord, and
//! Telegram.
//!
//! All secret fixtures are assembled at runtime via `concat!` / `format!` so
//! no source line contains a raw credential literal.

use dc_redact::{
    contains_secret, find_secret, redact_contextual, redact_secrets, redact_secrets_report,
};

struct Case {
    label: &'static str,
    expected_kind: &'static str,
    input: String,
    secret_body: String,
    preserved_prefix: &'static str,
    preserved_suffix: &'static str,
}

fn nine_negative_cases() -> Vec<Case> {
    // 1. URL-encoded OpenAI project key
    let openai_body = "AbCdEf1234567890GhIjKl1234567890MnOpQr";
    let openai_url = format!(
        "https://api.example.invalid/v1/chat?k={}%2D{}%2D{openai_body}&mode=fast",
        "sk", "proj"
    );

    // 2. JSON Unicode-escaped GitHub PAT
    let gh_body = "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Q";
    let gh_json = format!(r#"{{"detail":"{}\u005f{gh_body}","ok":true}}"#, "ghp");

    // 3. HashiCorp Vault service token (hvs.)
    let vault_body = "CAESIJ9kLm2Np4Qr6St8Uv0Wx2Yz";
    let vault_token = format!("{}{vault_body}", concat!("hv", "s."));

    // 4. PlanetScale service token (pscale_tkn_)
    let pscale_body = "AbCdEf1234567890_GhIjKl1234567890-MnOpQrSt";
    let pscale_token = format!("{}{pscale_body}", concat!("pscale_", "tkn_"));

    // 5. Doppler service token (dp.st.<env>.<40+ alnum>)
    let doppler_secret = "Ab1Cd2Ef3Gh4Ij5Kl6Mn7Op8Qr9St0Uv1Wx2Yz3Ab4";
    let doppler_token = format!("{}prd.{doppler_secret}", concat!("dp.", "st."));

    // 6. Mailgun API key (key-<32 hex>)
    let mailgun_hex = "0123456789abcdef0123456789abcdef";
    let mailgun_token = format!("{}{mailgun_hex}", concat!("ke", "y-"));

    // 7. Twilio API key (SK<32 hex>)
    let twilio_hex = "abcdef0123456789abcdef0123456789";
    let twilio_token = format!("{}{twilio_hex}", concat!("S", "K"));

    // 8. Discord bot token (<base64url(18-digit snowflake)>.<6>.<27+>)
    // "123456789012345678" base64url = "MTIzNDU2Nzg5MDEyMzQ1Njc4"
    let discord_sig = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-";
    let discord_token = format!(
        "{}{}.{}.{}",
        "MTIzNDU2Nzg5", "MDEyMzQ1Njc4", "Gh1Jk2", discord_sig
    );

    // 9. Telegram bot token (<8-10 digits>:AA<33 urlsafe>)
    let telegram_secret = "HdqTcvCH1vGWJxfSeofSAs0K5PALDsaw9";
    let telegram_token = format!("{}{}{telegram_secret}", "123456789", ":AA");

    vec![
        Case {
            label: "url-encoded openai key",
            expected_kind: "openai project api key",
            input: openai_url,
            secret_body: openai_body.to_string(),
            preserved_prefix: "https://api.example.invalid/v1/chat?k=",
            preserved_suffix: "&mode=fast",
        },
        Case {
            label: "json unicode-escaped github token",
            expected_kind: "github personal access token",
            input: gh_json,
            secret_body: gh_body.to_string(),
            preserved_prefix: r#"{"detail":""#,
            preserved_suffix: r#"","ok":true}"#,
        },
        Case {
            label: "hashicorp vault service token",
            expected_kind: "hashicorp vault service token",
            input: format!("DEBUG vault={vault_token} status=200"),
            secret_body: vault_body.to_string(),
            preserved_prefix: "DEBUG vault=",
            preserved_suffix: " status=200",
        },
        Case {
            label: "planetscale service token",
            expected_kind: "planetscale service token",
            input: format!("DEBUG ps={pscale_token} ok"),
            secret_body: pscale_body.to_string(),
            preserved_prefix: "DEBUG ps=",
            preserved_suffix: " ok",
        },
        Case {
            label: "doppler service token",
            expected_kind: "doppler service token",
            input: format!("DEBUG doppler={doppler_token} ok"),
            secret_body: doppler_secret.to_string(),
            preserved_prefix: "DEBUG doppler=",
            preserved_suffix: " ok",
        },
        Case {
            label: "mailgun api key",
            expected_kind: "mailgun api key",
            input: format!("DEBUG mg={mailgun_token} ok"),
            secret_body: mailgun_hex.to_string(),
            preserved_prefix: "DEBUG mg=",
            preserved_suffix: " ok",
        },
        Case {
            label: "twilio api key",
            expected_kind: "twilio api key",
            input: format!("DEBUG tw={twilio_token} ok"),
            secret_body: twilio_hex.to_string(),
            preserved_prefix: "DEBUG tw=",
            preserved_suffix: " ok",
        },
        Case {
            label: "discord bot token",
            expected_kind: "discord bot token",
            input: format!("DEBUG bot={discord_token} ok"),
            secret_body: discord_sig.to_string(),
            preserved_prefix: "DEBUG bot=",
            preserved_suffix: " ok",
        },
        Case {
            label: "telegram bot token",
            expected_kind: "telegram bot token",
            input: format!("DEBUG tg={telegram_token} ok"),
            secret_body: telegram_secret.to_string(),
            preserved_prefix: "DEBUG tg=",
            preserved_suffix: " ok",
        },
    ]
}

#[test]
fn all_nine_encoded_and_vendor_cases_are_detected_and_redacted() {
    let mut failures = Vec::new();
    for case in nine_negative_cases() {
        if !contains_secret(&case.input) {
            failures.push(format!("{}: contains_secret returned false", case.label));
        }
        match find_secret(&case.input) {
            Some(found) if found.name == case.expected_kind => {}
            other => failures.push(format!(
                "{}: find_secret returned {:?}, expected {:?}",
                case.label,
                other.map(|m| m.name),
                case.expected_kind
            )),
        }

        let report = redact_secrets_report(&case.input);
        if report.spans == 0 || !report.kinds.contains(&case.expected_kind) {
            failures.push(format!(
                "{}: report spans={} kinds={:?}",
                case.label, report.spans, report.kinds
            ));
        }

        let redacted = redact_secrets(&case.input);
        if redacted != report.text {
            failures.push(format!(
                "{}: redact_secrets and redact_secrets_report disagreed",
                case.label
            ));
        }
        if redacted.contains(&case.secret_body) {
            failures.push(format!(
                "{}: secret body leaked in redact_secrets: {redacted:?}",
                case.label
            ));
        }
        if !redacted.starts_with(case.preserved_prefix)
            || !redacted.ends_with(case.preserved_suffix)
        {
            failures.push(format!(
                "{}: surrounding syntax not preserved: {redacted:?}",
                case.label
            ));
        }
        if contains_secret(&redacted) {
            failures.push(format!(
                "{}: redacted output still triggers contains_secret: {redacted:?}",
                case.label
            ));
        }
        if redact_secrets(&redacted) != redacted {
            failures.push(format!(
                "{}: redact_secrets is not idempotent: {redacted:?}",
                case.label
            ));
        }

        let ctx = redact_contextual(&case.input);
        if ctx.contains(&case.secret_body) || contains_secret(&ctx) {
            failures.push(format!(
                "{}: redact_contextual leaked or did not converge: {ctx:?}",
                case.label
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn vault_batch_and_recovery_tokens_and_telegram_bot_url_are_redacted() {
    let body = "CAESIJ9kLm2Np4Qr6St8Uv0Wx2Yz";
    for (prefix, expected_kind) in [
        (concat!("hv", "b."), "hashicorp vault batch token"),
        (concat!("hv", "r."), "hashicorp vault recovery token"),
    ] {
        let line = format!("token={prefix}{body}");
        assert!(contains_secret(&line), "{expected_kind} not detected");
        assert_eq!(find_secret(&line).map(|m| m.name), Some(expected_kind));
        let out = redact_secrets(&line);
        assert!(!out.contains(body), "{expected_kind} leaked: {out:?}");
        assert!(!contains_secret(&out), "{expected_kind} did not converge");
    }

    // Telegram bot token inside standard Bot API URL (`/bot<token>/sendMessage`)
    let tg_secret = "HdqTcvCH1vGWJxfSeofSAs0K5PALDsaw9";
    let tg_url = format!(
        "https://api.telegram.org/bot{}{}{tg_secret}/sendMessage",
        "1234567890", ":AA"
    );
    assert!(contains_secret(&tg_url), "telegram bot URL not detected");
    assert_eq!(
        find_secret(&tg_url).map(|m| m.name),
        Some("telegram bot token")
    );
    let out = redact_secrets(&tg_url);
    assert!(!out.contains(tg_secret), "telegram URL leaked: {out:?}");
    assert!(
        out.starts_with("https://api.telegram.org/bot") && out.ends_with("/sendMessage"),
        "telegram URL structure broken: {out:?}"
    );
    assert!(!contains_secret(&out));
    let ctx = redact_contextual(&tg_url);
    assert!(!ctx.contains(tg_secret) && !contains_secret(&ctx));
}

#[test]
fn false_positive_guards_leave_ordinary_text_unchanged() {
    let hex32 = "0123456789abcdef".repeat(2);
    let tg_tail = "HdqTcvCH1vGWJxfSeofSAs0K5PALDsaw9";
    let safe_lines = vec![
        // Kebab-case identifiers and short uppercase prefixes
        "const handler = key-config-handler;".to_string(),
        "const FLAG = SK_TEST_VALUE;".to_string(),
        format!("{}{}", concat!("ke", "y-"), &hex32[..16]),
        format!("{}{hex32}00", concat!("ke", "y-")),
        format!("{}{}", concat!("S", "K"), &hex32[..16]),
        format!("{}{hex32}00", concat!("S", "K")),
        format!("DI{}{hex32}", concat!("S", "K")),
        format!("my_{}{hex32}", concat!("ke", "y-")),
        // Ordinary prose with % and \u escapes
        "progress is 100% complete and path is C:\\users\\dev\\file.txt".to_string(),
        "url query https://example.com/search?q=hello%20world%21&lang=en".to_string(),
        r#"{"greeting":"hello\u0020world\u0021","emoji":"\uD83D\uDE00"}"#.to_string(),
        // Non-matching colon-separated numbers and short/malformed Telegram-like strings
        "ratio 123456789:987654321 and port 12345678:8080".to_string(),
        format!("{}{}{tg_tail}", "12345", ":AA"),
        format!("{}{}{tg_tail}", "12345678901", ":AA"),
        format!("{}{}short", "123456789", ":AA"),
        format!("{}{}{tg_tail}EXTRA", "123456789", ":AA"),
        // Short/malformed Vault, PlanetScale, Doppler
        format!("{}shorttoken", concat!("hv", "s.")),
        format!("{}short", concat!("pscale_", "tkn_")),
        format!("{}prd.shorttoken", concat!("dp.", "st.")),
        format!("{}config_without_second_dot", concat!("dp.", "st.")),
        // Non-snowflake 3-segment dotted string (first segment decodes to ASCII letters, not digits)
        "YWJjZGVmZ2hpamtsbW5vcHFy.Gh1Jk2.AbCdEfGhIjKlMnOpQrStUvWxYz0123456789".to_string(),
    ];

    let mut flagged = Vec::new();
    for line in &safe_lines {
        if contains_secret(line) || redact_secrets(line) != *line {
            flagged.push((line.as_str(), find_secret(line).map(|m| m.name)));
        }
    }
    assert!(flagged.is_empty(), "false positives: {flagged:?}");
}
