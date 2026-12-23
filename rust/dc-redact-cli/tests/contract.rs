//! `dcredact` over real invocations: stdin to stdout, one JSON object, and the
//! same bytes the library produces.

use std::io::Write;
use std::process::{Command, Stdio};

use dc_redact::{RedactionMode, redact_secrets, redact_secrets_with_mode};
use serde_json::Value;

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    json: Value,
}

fn run(args: &[&str], stdin: &[u8]) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_dcredact"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("dcredact must start");
    let mut pipe = child.stdin.take().expect("stdin is piped");
    let body = stdin.to_vec();
    // A refusal can happen before the whole request is read, closing the pipe
    // under the writer; that is the behaviour under test, not a failure.
    let writer = std::thread::spawn(move || {
        let _ = pipe.write_all(&body);
    });
    let output = child.wait_with_output().expect("dcredact must finish");
    writer.join().expect("writer thread");
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert_eq!(
        stdout.matches('\n').count(),
        1,
        "stdout must be exactly one line: {stdout:?}"
    );
    let json: Value = serde_json::from_str(stdout.trim_end())
        .unwrap_or_else(|err| panic!("stdout is not one JSON object ({err}): {stdout:?}"));
    assert!(json.is_object(), "stdout must be an object: {stdout:?}");
    Run {
        code: output.status.code(),
        stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        json,
    }
}

fn request(text: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "text": text })).expect("request renders")
}

/// A credential assembled at run time, so this file is not one.
fn github_token() -> String {
    format!("{}{}{}", "gh", "p_", "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Q")
}

fn assert_refused(run: &Run, needle: &str) {
    assert_eq!(
        run.code,
        Some(2),
        "a refusal is exit 2; stderr: {}",
        run.stderr
    );
    assert_eq!(run.json["ok"], false);
    assert_eq!(
        run.json["redaction_ran"], false,
        "a refusal must say redaction did not run"
    );
    assert!(
        run.json.get("text").is_none(),
        "a refusal must never carry text: {}",
        run.stdout
    );
    let error = run.json["error"].as_str().expect("error is a string");
    assert!(error.contains(needle), "error {error:?} lacks {needle:?}");
}

#[test]
fn redacts_a_credential_and_says_redaction_ran() {
    let token = github_token();
    let text = format!("export GH_TOKEN={token}\nplain line\r\nsecond {token} again\n");
    let run = run(&["redact"], &request(&text));
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    assert_eq!(run.json["ok"], true);
    assert_eq!(run.json["id"], "dcredact");
    assert_eq!(run.json["component"], "dc-redact");
    assert_eq!(run.json["schema_version"], 1);
    assert_eq!(run.json["redaction_ran"], true);
    let out = run.json["text"].as_str().expect("text");
    assert!(!out.contains(&token), "the token survived: {out:?}");
    assert!(
        out.contains("plain line\r\n"),
        "line endings are kept: {out:?}"
    );
    assert_eq!(run.json["redacted_lines"], 2);
    // `GH_TOKEN=<token>` matches two shapes over one span (the vendor token
    // and a credential assigned to a named key). The earlier expectation named
    // only the first, which was the undercount this field used to have.
    assert_eq!(run.json["redacted_spans"], 2);
    assert_eq!(
        run.json["kinds"],
        serde_json::json!([
            "credential assigned to a named key",
            "github personal access token"
        ])
    );
    assert_eq!(run.json["input_bytes"], text.len());
    assert_eq!(run.json["output_bytes"], out.len());
}

/// A second vendor shape, assembled at run time like the first.
fn aws_key_id() -> String {
    format!("{}{}", "AK", "IAQYPD7W3KXN2MZB5T")
}

#[test]
fn counts_every_span_and_names_every_kind_on_one_line() {
    let github = github_token();
    let aws = aws_key_id();
    let text = format!("export A={github} B={aws}\nplain\nthird {github}\n");
    let run = run(&["redact"], &request(&text));
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    let out = run.json["text"].as_str().expect("text");
    assert!(!out.contains(&github) && !out.contains(&aws), "{out:?}");
    assert_eq!(run.json["redacted_lines"], 2);
    assert_eq!(
        run.json["redacted_spans"], 3,
        "two spans on line one and one on line three: {}",
        run.stdout
    );
    assert_eq!(
        run.json["kinds"],
        serde_json::json!(["aws access key id", "github personal access token"]),
        "{}",
        run.stdout
    );
}

/// A chain of JWTs joined by `-` is scanned across every segment window in
/// one pass, so all 20 overlapping tokens merge and redact on pass 1 without
/// leaking any token or falling back to whole-line redaction.
#[test]
fn a_chain_of_hyphen_joined_jwts_redacts_in_a_single_pass() {
    let jwt = format!(
        "{}{}.{}.{}",
        "ey",
        "JhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
        "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
        "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
    );
    let chain = vec![jwt.as_str(); 20].join("-");
    let text = format!("seen {chain}\n");
    let run = run(&["redact"], &request(&text));
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    let out = run.json["text"].as_str().expect("text");
    assert!(!out.contains("JhbGci"), "a token survived: {out:?}");
    assert!(out.starts_with("seen "), "prefix preserved: {out:?}");
    assert_eq!(
        out.matches("chars)").count(),
        1,
        "one merged chain marker: {out:?}"
    );
    assert_eq!(run.json["redacted_lines"], 1);
    assert_eq!(
        run.json["redacted_spans"], 1,
        "merged chain redacts on pass 1: {}",
        run.stdout
    );
    assert_eq!(
        run.json["kinds"],
        serde_json::json!(["json web token"]),
        "{}",
        run.stdout
    );
}

#[test]
fn clean_text_still_reports_that_redaction_ran() {
    let run = run(&["redact"], &request("nothing to hide here\n"));
    assert_eq!(run.code, Some(0));
    assert_eq!(run.json["redaction_ran"], true);
    assert_eq!(run.json["text"], "nothing to hide here\n");
    assert_eq!(run.json["redacted_lines"], 0);
    assert_eq!(run.json["redacted_spans"], 0);
    assert_eq!(run.json["kinds"], serde_json::json!([]));
}

#[test]
fn no_command_means_redact() {
    let run = run(&[], &request("hello"));
    assert_eq!(run.code, Some(0));
    assert_eq!(run.json["redaction_ran"], true);
}

#[test]
fn empty_text_is_a_valid_request() {
    let run = run(&["redact"], &request(""));
    assert_eq!(run.code, Some(0));
    assert_eq!(run.json["text"], "");
    assert_eq!(run.json["redaction_ran"], true);
}

#[test]
fn text_over_the_limit_is_refused_loudly() {
    let text = "a".repeat(dc_redact_cli::MAX_TEXT_BYTES + 1);
    let run = run(&["redact"], &request(&text));
    assert_refused(&run, "limit");
}

#[test]
fn text_at_the_limit_is_accepted() {
    let text = "a".repeat(dc_redact_cli::MAX_TEXT_BYTES);
    let run = run(&["redact"], &request(&text));
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    assert_eq!(run.json["redaction_ran"], true);
}

#[test]
fn a_request_over_the_read_bound_is_refused_not_truncated() {
    // Valid JSON whose text is tiny, padded past the read bound with
    // whitespace: a reader that stopped at the bound would parse a shorter
    // request and run it.
    let mut body = br#"{"text":"x"}"#.to_vec();
    body.extend(std::iter::repeat_n(
        b' ',
        dc_redact_cli::MAX_REQUEST_BYTES as usize,
    ));
    let run = run(&["redact"], &body);
    assert_refused(&run, "larger than");
}

#[test]
fn malformed_requests_are_refused() {
    for (label, body) in [
        ("not json", &b"not json"[..]),
        ("empty", &b""[..]),
        ("blank", &b"  \n"[..]),
        ("array", &b"[1]"[..]),
        ("missing text", &br#"{}"#[..]),
        ("text is not a string", &br#"{"text":5}"#[..]),
        ("text is null", &br#"{"text":null}"#[..]),
        ("unknown field", &br#"{"text":"a","extra":1}"#[..]),
        ("duplicate-free but truncated", &br#"{"text":"a""#[..]),
        ("invalid utf-8", &b"{\"text\":\"\xff\"}"[..]),
    ] {
        let run = run(&["redact"], body);
        assert_eq!(run.code, Some(2), "{label}: {}", run.stdout);
        assert_eq!(run.json["ok"], false, "{label}");
        assert_eq!(run.json["redaction_ran"], false, "{label}");
        assert!(run.json.get("text").is_none(), "{label}: {}", run.stdout);
    }
}

#[test]
fn an_unknown_command_is_refused_without_reading_stdin() {
    let run = run(&["frobnicate"], b"");
    assert_refused(&run, "unknown command");
}

#[test]
fn version_and_health_answer_without_a_request() {
    for flag in ["--version", "-V", "-v", "version"] {
        let run = run(&[flag], b"");
        assert_eq!(run.code, Some(0), "{flag}");
        assert_eq!(run.json["id"], "dcredact");
        assert_eq!(run.json["component"], "dc-redact");
        assert_eq!(run.json["version"], env!("CARGO_PKG_VERSION"));
    }
    let health = run(&["health"], b"");
    assert_eq!(health.code, Some(0));
    assert_eq!(health.json["ok"], true);
    assert_eq!(health.json["id"], "dcredact");
    assert_eq!(health.json["schema_version"], 1);
    assert_eq!(
        health.json["limits"]["max_text_bytes"],
        dc_redact_cli::MAX_TEXT_BYTES
    );
    assert_eq!(
        health.json["limits"]["max_request_bytes"],
        dc_redact_cli::MAX_REQUEST_BYTES
    );
}

/// Every line of the dc-verify secret corpus (the labelled secret and clean
/// lines the secret gate is measured on) plus the Google OAuth fixtures, run
/// through the binary one text at a time and as a single multi-line text.
#[test]
fn output_equals_the_library_over_the_existing_fixtures() {
    let corpus = include_str!("../../dc-verify/tests/corpus/secrets.tsv");
    let holdout = include_str!("../../dc-verify/tests/corpus/secrets_holdout.tsv");
    let holdout_2 = include_str!("../../dc-verify/tests/corpus/secrets_holdout_2.tsv");
    let mut lines: Vec<String> = [corpus, holdout, holdout_2]
        .iter()
        .flat_map(|file| file.lines())
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .filter_map(|line| line.splitn(4, '\t').nth(3).map(str::to_string))
        .collect();
    for token in [
        concat!("ya", "29.", "a0FAKEfake-Token_notReal.0123456789abcdefXYZ"),
        concat!("ya", "29.", "dr.", "FAKEfake-0123456789abcdefghijKLMN"),
        concat!("1/", "/", "0gFAKEfakeRefresh-Token_notReal0123456789ab"),
    ] {
        lines.push(token.to_string());
        lines.push(format!(r#"{{"detail":"{token}","code":401}}"#));
        lines.push(format!(
            "GET https://example.invalid/cb?v={token}&scope=email HTTP/1.1"
        ));
    }
    assert!(
        lines.len() > 100,
        "the corpus did not load: {} lines",
        lines.len()
    );

    let mut redacted_any = false;
    for line in &lines {
        let run = run(&["redact"], &request(line));
        assert_eq!(run.code, Some(0), "{line:?}: {}", run.stdout);
        let want = redact_secrets_with_mode(line, RedactionMode::StrictEgress);
        redacted_any |= want != *line;
        assert_eq!(
            run.json["text"],
            want.as_str(),
            "binary and library disagree on {line:?}"
        );
        assert_eq!(run.json["redaction_ran"], true);
    }
    assert!(
        redacted_any,
        "the corpus redacted nothing, so this proved nothing"
    );

    let whole = lines.join("\n") + "\n";
    let run = run(&["redact"], &request(&whole));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        run.json["text"],
        redact_secrets_with_mode(&whole, RedactionMode::StrictEgress).as_str()
    );
}

#[test]
fn redacts_json_escaped_inline_and_multiline_header_line_pem_keys() {
    let ec_head = concat!("-----BEGIN EC PRIVATE", " KEY-----");
    let ec_end = concat!("-----END EC PRIVATE", " KEY-----");
    let rsa_head = concat!("-----BEGIN RSA PRIVATE", " KEY-----");
    let rsa_end = concat!("-----END RSA PRIVATE", " KEY-----");
    let body1 = "MHcCAQEEIReproSecretKeyBody0123456789abcdef+/==";
    let body2 = "MIIEowIBAAKCAQEAInlineSecondLineKeyMaterial99==";

    // 1. JSON-escaped EC key
    let json_case = format!(
        r#"{{"type":"service_account","private_key":"{ec_head}\n{body1}\n{ec_end}\n","client_email":"sa@example.iam.gserviceaccount.com"}}"#
    );
    let r1 = run(&["redact"], &request(&json_case));
    assert_eq!(r1.code, Some(0), "stderr: {}", r1.stderr);
    assert_eq!(r1.json["ok"], true);
    assert_eq!(r1.json["redaction_ran"], true);
    let out1 = r1.json["text"].as_str().expect("text");
    assert!(!out1.contains(body1), "leaked body1: {out1}");
    assert!(!out1.contains(ec_end), "leaked footer: {out1}");
    let parsed: Value = serde_json::from_str(out1).expect("redacted JSON must remain valid");
    assert_eq!(parsed["client_email"], "sa@example.iam.gserviceaccount.com");

    // 2. Single-line inline key
    let inline_case = format!("key: {rsa_head} {body1} {rsa_end} end");
    let r2 = run(&["redact"], &request(&inline_case));
    assert_eq!(r2.code, Some(0), "stderr: {}", r2.stderr);
    assert_eq!(r2.json["ok"], true);
    assert_eq!(r2.json["redaction_ran"], true);
    let out2 = r2.json["text"].as_str().expect("text");
    assert!(!out2.contains(body1), "leaked body1: {out2}");
    assert!(!out2.contains(rsa_end), "leaked footer: {out2}");
    assert!(
        out2.starts_with("key: ") && out2.ends_with(" end"),
        "{out2}"
    );

    // 3. Multiline key with inline line-1 bytes
    let multiline_case = format!("{rsa_head} {body1}\n{body2}\n{rsa_end}\nafter\n");
    let r3 = run(&["redact"], &request(&multiline_case));
    assert_eq!(r3.code, Some(0), "stderr: {}", r3.stderr);
    assert_eq!(r3.json["ok"], true);
    assert_eq!(r3.json["redaction_ran"], true);
    let out3 = r3.json["text"].as_str().expect("text");
    assert!(!out3.contains(body1), "leaked body1: {out3}");
    assert!(!out3.contains(body2), "leaked body2: {out3}");
    assert!(!out3.contains(rsa_end), "leaked footer: {out3}");
    assert!(out3.ends_with("\nafter\n"), "{out3}");
}

#[test]
fn redacts_encoded_composed_and_vendor_tokens_with_kinds_and_convergence() {
    let cases: Vec<(&str, String, &str, &str)> = vec![
        (
            "url_encoded_openai",
            format!(
                "https://api.example.com/?k={}%2D{}%2D{}",
                "sk", "proj", "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"
            ),
            "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm",
            "openai project api key",
        ),
        (
            "json_escaped_github",
            format!(
                r#"{{"token":"{}\u005f{}"}}"#,
                "ghp", "0123456789abcdefghijklmnopqrstuvwxyzAB"
            ),
            "0123456789abcdefghijklmnopqrstuvwxyzAB",
            "github personal access token",
        ),
        (
            "composed_json_url_openai",
            format!(
                r#"{{"url":"https://api.example.com/?k={}\u00252D{}\u00252D{}"}}"#,
                "sk", "proj", "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"
            ),
            "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm",
            "openai project api key",
        ),
        (
            "vault_hvs",
            format!("v={}{}", "hvs.", "CAESIJAbCdEf0123456789AbCdEf0123456789"),
            "CAESIJAbCdEf0123456789AbCdEf0123456789",
            "hashicorp vault service token",
        ),
        (
            "planetscale",
            format!(
                "p={}{}",
                "pscale_tkn_", "AbCdEf0123456789GhIjKl0123456789MnOpQrStUv"
            ),
            "AbCdEf0123456789GhIjKl0123456789MnOpQrStUv",
            "planetscale token",
        ),
        (
            "doppler",
            format!(
                "d={}{}",
                "dp.st.prd.", "AbCdEf0123456789GhIjKl0123456789MnOpQrSt"
            ),
            "AbCdEf0123456789GhIjKl0123456789MnOpQrSt",
            "doppler token",
        ),
        (
            "mailgun",
            format!("m={}{}", "key-", "0123456789abcdef0123456789abcdef"),
            "0123456789abcdef0123456789abcdef",
            "mailgun api key",
        ),
        (
            "twilio",
            format!("t={}{}", "SK", "0123456789abcdef0123456789abcdef"),
            "0123456789abcdef0123456789abcdef",
            "twilio api key",
        ),
        (
            "discord",
            format!(
                "dc={}.{}.{}",
                "MTIzNDU2Nzg5MDEyMzQ1Njc4", "GhIjKl", "MnOpQrStUvWxYz0123456789abcdefg"
            ),
            "MnOpQrStUvWxYz0123456789abcdefg",
            "discord bot token",
        ),
        (
            "telegram",
            format!(
                "https://api.telegram.org/bot{}:{}/getMe",
                "123456789", "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawX"
            ),
            "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawX",
            "telegram bot token",
        ),
    ];

    for (label, input, leak, expected_kind) in cases {
        let r = run(&["redact"], &request(&input));
        assert_eq!(r.code, Some(0), "{label}: stderr={}", r.stderr);
        assert_eq!(r.json["ok"], true, "{label}: {}", r.stdout);
        assert_eq!(r.json["redaction_ran"], true, "{label}: {}", r.stdout);
        let spans = r.json["redacted_spans"].as_u64().unwrap_or(0);
        assert!(spans >= 1, "{label}: expected >= 1 spans: {}", r.stdout);
        let out = r.json["text"].as_str().expect("text");
        assert!(!out.contains(leak), "{label}: leaked {leak:?} in {out:?}");
        let kinds = r.json["kinds"].as_array().expect("kinds array");
        assert!(
            kinds.iter().any(|k| k.as_str() == Some(expected_kind)),
            "{label}: expected kind {expected_kind:?} in {kinds:?}"
        );
    }
}

/// `dcredact` is the last thing between a report and the network, so it runs
/// the strict profile: a value the default profile reads as a placeholder, an
/// opaque `Authorization` value and a short cookie are all withheld.
#[test]
fn redact_uses_the_strict_egress_profile() {
    let cases = [
        (
            "fake-worded password",
            format!("{}=\"fake-password-123\"\nkeep\n", "password"),
            "fake-password-123",
            "credential assigned to a named key",
        ),
        (
            "double-brace value",
            format!("{}=\"{{{{live_key_9f8e}}}}\"\nkeep\n", "api_key"),
            "live_key_9f8e",
            "credential assigned to a named key",
        ),
        (
            "angle-bracket value",
            format!("{}=\"<prod-token-9f8e>\"\nkeep\n", "api_key"),
            "prod-token-9f8e",
            "credential assigned to a named key",
        ),
        (
            "short unclosed quoted password",
            format!("{}=\"abc\nkeep\n", "password"),
            "abc",
            "credential assigned to a named key",
        ),
        (
            "opaque Authorization value",
            format!("{}: Opaque abcdef123456\nkeep\n", "Authorization"),
            "abcdef123456",
            "http authorization header",
        ),
        (
            "unclosed quoted Authorization header",
            format!(
                "{}: \"{} UnclosedAuth999\nkeep\n",
                "Authorization", "Bearer"
            ),
            "UnclosedAuth999",
            "http authorization header",
        ),
        (
            "short cookie",
            format!("{}: session=abc123\nkeep\n", "Cookie"),
            "abc123",
            "http cookie header",
        ),
    ];
    for (label, input, needle, kind) in cases {
        assert!(
            redact_secrets(&input).contains(needle),
            "{label}: the default profile already covers this; the case proves nothing"
        );
        let r = run(&["redact"], &request(&input));
        assert_eq!(r.code, Some(0), "{label}: {} {}", r.stderr, r.stdout);
        assert_eq!(r.json["ok"], true, "{label}");
        assert_eq!(r.json["redaction_ran"], true, "{label}");
        let out = r.json["text"].as_str().expect("text");
        assert!(!out.contains(needle), "{label}: leaked in {out:?}");
        assert!(
            out.ends_with("\nkeep\n"),
            "{label}: redacted too far: {out:?}"
        );
        assert_eq!(r.json["redacted_lines"], 1, "{label}");
        let kinds = r.json["kinds"].as_array().expect("kinds");
        assert!(
            kinds.iter().any(|k| k.as_str() == Some(kind)),
            "{label}: expected kind {kind:?} in {kinds:?}"
        );
        // Its own output is a fixed point: redacting it again changes nothing.
        let again = run(&["redact"], &request(out));
        assert_eq!(again.code, Some(0), "{label}: {}", again.stderr);
        assert_eq!(again.json["text"], out, "{label}: not idempotent");
        assert_eq!(again.json["redacted_lines"], 0, "{label}");
    }

    // A reference is not a literal, and stays readable.
    let references = "password = get_password()\ntoken: ${{ secrets.GH }}\npassword=$DB_PASSWORD\n";
    let r = run(&["redact"], &request(references));
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    assert_eq!(r.json["text"], references);
    assert_eq!(r.json["redacted_lines"], 0);
}
