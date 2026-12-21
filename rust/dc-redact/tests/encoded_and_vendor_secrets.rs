//! Regression and parity tests for encoded secrets (URL percent-encoding,
//! JSON Unicode escaping, composed encodings) and the seven vendor token
//! families (HashiCorp Vault, PlanetScale, Doppler, Mailgun, Twilio, Discord,
//! Telegram).
//!
//! Every test credential is assembled with `concat!` or at runtime so no
//! source line carries a literal secret.

use dc_redact::{
    contains_secret, find_secret, redact_contextual, redact_secrets, redact_secrets_report,
};

fn url_encoded_openai_key() -> String {
    format!(
        "https://api.example.com/v1/chat?key={}%2D{}%2D{}",
        "sk", "proj", "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"
    )
}

fn json_escaped_github_token() -> String {
    format!(
        r#"{{"token":"{}\u005f{}"}}"#,
        "ghp", "0123456789abcdefghijklmnopqrstuvwxyzAB"
    )
}

fn composed_json_url_openai_key() -> String {
    format!(
        r#"{{"url":"https://api.example.com/v1?k={}\u00252D{}\u00252D{}"}}"#,
        "sk", "proj", "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"
    )
}

fn vault_service_token() -> String {
    format!("{}{}", "hvs.", "CAESIJAbCdEf0123456789AbCdEf0123456789")
}

fn vault_batch_token() -> String {
    format!("{}{}", "hvb.", "AAAAAQITAbCdEf0123456789AbCdEf01234567")
}

fn vault_recovery_token() -> String {
    format!("{}{}", "hvr.", "RecovToken0123456789AbCdEf0123456789")
}

fn planetscale_token() -> String {
    format!(
        "{}{}",
        "pscale_tkn_", "AbCdEf0123456789GhIjKl0123456789MnOpQrStUv"
    )
}

fn doppler_token() -> String {
    format!(
        "{}{}",
        "dp.st.prd.", "AbCdEf0123456789GhIjKl0123456789MnOpQrSt"
    )
}

fn mailgun_key() -> String {
    format!("{}{}", "key-", "0123456789abcdef0123456789abcdef")
}

fn twilio_key() -> String {
    format!("{}{}", "SK", "0123456789abcdef0123456789abcdef")
}

fn discord_bot_token() -> String {
    // base64("123456789012345678") = MTIzNDU2Nzg5MDEyMzQ1Njc4 (24 chars)
    format!(
        "{}.{}.{}",
        "MTIzNDU2Nzg5MDEyMzQ1Njc4", "GhIjKl", "MnOpQrStUvWxYz0123456789abcdefg"
    )
}

fn telegram_bot_token() -> String {
    format!("{}:{}", "123456789", "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawX")
}

fn assert_fully_redacted(label: &str, input: &str, leak_marker: &str, expected_kind: &str) {
    assert!(
        contains_secret(input),
        "{label}: contains_secret returned false for {input:?}"
    );
    let found = find_secret(input);
    assert!(
        found.is_some(),
        "{label}: find_secret returned None for {input:?}"
    );
    let report = redact_secrets_report(input);
    assert!(
        report.spans >= 1,
        "{label}: expected >= 1 redacted span, got {:?}",
        report
    );
    assert!(
        report.kinds.contains(&expected_kind),
        "{label}: expected kind {expected_kind:?} in {:?}",
        report.kinds
    );
    assert!(
        !report.text.contains(leak_marker),
        "{label}: secret tail {leak_marker:?} leaked in {:?}",
        report.text
    );
    assert!(
        !contains_secret(&report.text),
        "{label}: redacted output still triggers contains_secret: {:?}",
        report.text
    );
    assert_eq!(
        redact_secrets(&report.text),
        report.text,
        "{label}: redaction is not idempotent"
    );

    let contextual = redact_contextual(input);
    assert!(
        !contextual.contains(leak_marker),
        "{label}: redact_contextual leaked {leak_marker:?} in {contextual:?}"
    );
    assert!(
        !contains_secret(&contextual),
        "{label}: redact_contextual output still triggers contains_secret: {contextual:?}"
    );
}

#[test]
fn all_nine_probe_cases_are_detected_and_redacted() {
    let openai_url = url_encoded_openai_key();
    assert_fully_redacted(
        "url_encoded_openai_key",
        &openai_url,
        "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm",
        "openai project api key",
    );

    let gh_json = json_escaped_github_token();
    assert_fully_redacted(
        "json_escaped_github_token",
        &gh_json,
        "0123456789abcdefghijklmnopqrstuvwxyzAB",
        "github personal access token",
    );

    let vault = vault_service_token();
    assert_fully_redacted(
        "vault_hvs",
        &format!("VAULT_TOKEN={vault}"),
        "CAESIJAbCdEf0123456789AbCdEf0123456789",
        "hashicorp vault service token",
    );

    let pscale = planetscale_token();
    assert_fully_redacted(
        "planetscale_token",
        &format!("PSCALE={pscale}"),
        "AbCdEf0123456789GhIjKl0123456789MnOpQrStUv",
        "planetscale token",
    );

    let doppler = doppler_token();
    assert_fully_redacted(
        "doppler_token",
        &format!("DOPPLER_TOKEN={doppler}"),
        "AbCdEf0123456789GhIjKl0123456789MnOpQrSt",
        "doppler token",
    );

    let mailgun = mailgun_key();
    assert_fully_redacted(
        "mailgun_key",
        &format!("MAILGUN_KEY={mailgun}"),
        "0123456789abcdef0123456789abcdef",
        "mailgun api key",
    );

    let twilio = twilio_key();
    assert_fully_redacted(
        "twilio_key",
        &format!("TWILIO_KEY={twilio}"),
        "0123456789abcdef0123456789abcdef",
        "twilio api key",
    );

    let discord = discord_bot_token();
    assert_fully_redacted(
        "discord_bot_token",
        &format!("DISCORD={discord}"),
        "MnOpQrStUvWxYz0123456789abcdefg",
        "discord bot token",
    );

    let telegram = telegram_bot_token();
    assert_fully_redacted(
        "telegram_bot_token",
        &format!("https://api.telegram.org/bot{telegram}/getMe"),
        "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawX",
        "telegram bot token",
    );
}

#[test]
fn vault_batch_and_recovery_tokens_and_url_carriers_are_redacted() {
    let hvb = vault_batch_token();
    assert_fully_redacted(
        "vault_hvb",
        &format!("token: {hvb}"),
        "AAAAAQITAbCdEf0123456789AbCdEf01234567",
        "hashicorp vault batch token",
    );

    let hvr = vault_recovery_token();
    assert_fully_redacted(
        "vault_hvr",
        &format!("token: {hvr}"),
        "RecovToken0123456789AbCdEf0123456789",
        "hashicorp vault recovery token",
    );

    let twilio = twilio_key();
    assert_fully_redacted(
        "twilio_in_url_path",
        &format!("https://api.twilio.com/2010-04-01/Accounts/{twilio}/Messages.json"),
        "0123456789abcdef0123456789abcdef",
        "twilio api key",
    );

    let mailgun = mailgun_key();
    assert_fully_redacted(
        "mailgun_in_url",
        &format!("https://api:{mailgun}@api.mailgun.net/v3/example.com/messages"),
        "0123456789abcdef0123456789abcdef",
        "mailgun api key",
    );

    let telegram = telegram_bot_token();
    assert_fully_redacted(
        "telegram_bare",
        &format!("TG_BOT={telegram}"),
        "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawX",
        "telegram bot token",
    );
}

#[test]
fn composed_encodings_and_quoted_join_with_escapes_are_redacted() {
    // 1. JSON-escaped URL-encoded OpenAI key (\u00252D -> %2D -> -)
    let composed = composed_json_url_openai_key();
    assert_fully_redacted(
        "composed_json_url_openai",
        &composed,
        "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm",
        "openai project api key",
    );

    // 2. Double URL-encoded OpenAI key (%252D -> %2D -> -)
    let double_url = format!(
        "https://api.example.com/?k={}%252D{}%252D{}",
        "sk", "proj", "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"
    );
    assert_fully_redacted(
        "double_url_encoded_openai",
        &double_url,
        "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm",
        "openai project api key",
    );

    // 3. Quoted literal join composed with JSON Unicode escapes
    let joined_json = format!(
        r#"const k = "{}\u002d" + "{}\u002d{}";"#,
        "sk", "proj", "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"
    );
    assert_fully_redacted(
        "quoted_join_plus_json_unicode",
        &joined_json,
        "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm",
        "openai project api key",
    );

    // 4. Boundary-decoded token (%20 before AKIA...)
    let boundary_encoded = format!(
        "https://example.com/?q=hello%20{}{}",
        "AKIA", "IOSFODNN7EXAMPLE"
    );
    assert_fully_redacted(
        "boundary_percent_encoded_aws",
        &boundary_encoded,
        "IOSFODNN7EXAMPLE",
        "aws access key id",
    );
}

#[test]
fn adversarial_percent25_chains_are_bounded_and_do_not_panic() {
    let chain = format!("data={}", "%25".repeat(20_000));
    assert!(!contains_secret(&chain));
    assert_eq!(redact_secrets(&chain), chain);

    // Triple-encoded %25252D exceeds the 2-pass decode cap and must not hang.
    let triple = format!(
        "k={}%25252D{}%25252D{}",
        "sk", "proj", "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"
    );
    let _ = redact_secrets(&triple);
}

#[test]
fn ordinary_identifiers_hex_hashes_and_urls_are_not_false_positives() {
    let benign_lines = [
        "commit 0123456789abcdef0123456789abcdef01234567",
        "sha256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "md5=0123456789abcdef0123456789abcdef",
        "key-management-service-configuration-helper",
        "key-0123456789abcdef0123456789abcdef0000", // 36 hex, not 32
        "MASK0123456789abcdef0123456789abcdef",     // SK preceded by letters
        "SK0123456789abcdef0123456789abcdef00",     // 34 hex, not 32
        "https://example.com/search?q=hello%20world&page=2&sort=asc%2Ddesc",
        r#"{"greeting":"hello\u0020world","note":"plain\u005ftext"}"#,
        "MyVeryLongModuleNameHere.Helper.SomeVeryLongImplementationClassName",
        "1700000000:all_lowercase_log_identifier_35char",
        "hvs.short",
        "pscale_tkn_short",
        "dp.st.short",
    ];
    for line in benign_lines {
        assert!(
            !contains_secret(line),
            "false positive in contains_secret for {line:?}"
        );
        assert_eq!(
            redact_secrets(line),
            line,
            "false positive rewrite in redact_secrets for {line:?}"
        );
    }
}
