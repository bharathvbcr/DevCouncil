//! A binary diff has a marker and no hunk. The bytes are not in the diff, so
//! a planned path in that state has to be read from the working tree — a text
//! hunk elsewhere in the same diff does not make the binary path clean.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const TEXT: &str = "diff --git a/src/ok.rs b/src/ok.rs
--- a/src/ok.rs
+++ b/src/ok.rs
@@ -1 +1 @@
-pub fn ok() -> u8 { 0 }
+pub fn ok() -> u8 { 1 }
";

fn secret() -> String {
    concat!("AKIA", "IOSFODNN7EXAMPLE").to_string()
}

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "dcv-binhunk-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(base.join("src")).unwrap();
        Self(base)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn check(root: &std::path::Path, planned: &str, diff: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_dcverify"))
        .args(["check", "--root"])
        .arg(root)
        .args(["--planned", planned])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(diff.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_planned_binary_path_with_no_hunk_is_not_clean() {
    let root = Root::new();
    let key = secret();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    std::fs::write(root.0.join("secret.bin"), format!("\0{key}\0")).unwrap();
    let diff = format!(
        "{TEXT}diff --git a/secret.bin b/secret.bin\nBinary files a/secret.bin and b/secret.bin differ\n"
    );
    let reply = check(&root.0, "src/ok.rs\nsecret.bin", &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    let scanned = reply.contains("\"gate\":\"secret_scan\"")
        || reply.contains("stub_ast_degraded\":[") && !reply.contains("stub_ast_degraded\":[]");
    assert!(
        scanned,
        "binary path with no hunk scanned clean beside a text hunk: {reply}"
    );
    assert!(
        !reply.contains(&key),
        "the reply quotes the credential in full"
    );
}

#[test]
fn a_backslash_binary_name_is_scanned_at_that_spelling() {
    let root = Root::new();
    let key = secret();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    std::fs::create_dir_all(root.0.join("assets")).unwrap();
    // The slash twin is clean. A scan that normalizes `\` to `/` before
    // opening reads this file and reports the binary path clean.
    std::fs::write(root.0.join("assets").join("blob.bin"), b"clean\n").unwrap();
    let spelled = "assets\\blob.bin";
    std::fs::write(root.0.join(spelled), format!("\0{key}\0")).unwrap();
    let quoted = spelled.replace('\\', "\\\\");
    let diff = format!(
        "{TEXT}diff --git \"a/{quoted}\" \"b/{quoted}\"\nBinary files \"a/{quoted}\" and \"b/{quoted}\" differ\n"
    );
    let reply = check(&root.0, &format!("src/ok.rs\n{spelled}"), &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    assert!(
        reply.contains("\"gate\":\"secret_scan\""),
        "backslash binary path was not secret-scanned: {reply}"
    );
    assert!(
        reply.contains("assets\\\\blob.bin"),
        "finding path is not the diff's spelling: {reply}"
    );
    assert!(
        !reply.contains(&key),
        "the reply quotes the credential in full"
    );
}

#[test]
fn adv_key_past_the_probe_is_not_clean() {
    let root = Root::new();
    let key = secret();
    let mut body = vec![0u8];
    body.extend(std::iter::repeat_n(b'B', 9000));
    body.push(b'\n');
    body.extend(format!("let aws_key = \"{key}\";\n").into_bytes());
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    std::fs::write(root.0.join("secret.bin"), &body).unwrap();
    let diff = format!(
        "{TEXT}diff --git a/secret.bin b/secret.bin\nBinary files a/secret.bin and b/secret.bin differ\n"
    );
    let reply = check(&root.0, "src/ok.rs\nsecret.bin", &diff);
    assert!(reply.contains("\"ok\":true"), "the check did not run");
    let scanned = reply.contains("\"gate\":\"secret_scan\"")
        || (reply.contains("stub_ast_degraded\":[") && !reply.contains("stub_ast_degraded\":[]"));
    assert!(scanned, "key past the binary probe was a clean scan");
    assert!(!reply.contains(&key), "the reply quotes the credential");
}

#[cfg(unix)]
#[test]
fn adv_binary_symlink_target_is_not_in_the_reply() {
    let root = Root::new();
    let sentinel = "FOLLOWED-SYMLINK-BYTES";
    let outside = root.0.join("outside");
    std::fs::write(&outside, sentinel.as_bytes()).unwrap();
    std::os::unix::fs::symlink(&outside, root.0.join("secret.bin")).unwrap();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    let diff = format!(
        "{TEXT}diff --git a/secret.bin b/secret.bin\nBinary files a/secret.bin and b/secret.bin differ\n"
    );
    let reply = check(&root.0, "secret.bin", &diff);
    assert!(
        !reply.contains(sentinel),
        "a binary symlink target was read"
    );
    let refused = (reply.contains("binary_scan_degraded\":[")
        && !reply.contains("binary_scan_degraded\":[]"))
        || reply.contains("\"ok\":false");
    assert!(refused, "a binary symlink was a clean scan");
}

#[cfg(unix)]
#[test]
fn a_planned_binary_symlink_is_not_followed() {
    let root = Root::new();
    let key = secret();
    let outside = root.0.join("outside");
    std::fs::write(&outside, &key).unwrap();
    std::os::unix::fs::symlink(&outside, root.0.join("secret.bin")).unwrap();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    let diff = format!(
        "{TEXT}diff --git a/secret.bin b/secret.bin\nBinary files a/secret.bin and b/secret.bin differ\n"
    );
    let reply = check(&root.0, "secret.bin", &diff);
    assert!(
        !reply.contains(&key),
        "a symlink target's bytes were quoted"
    );
    let refused = reply.contains("binary_scan_degraded\":[")
        && !reply.contains("binary_scan_degraded\":[]")
        || reply.contains("\"ok\":false");
    assert!(
        refused,
        "a binary symlink was treated as a clean scan: {reply}"
    );
}

#[test]
fn a_deleted_binary_path_is_not_an_unreadable_read() {
    let root = Root::new();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    let diff = format!(
        "{TEXT}diff --git a/old.bin b/old.bin\ndeleted file mode 100644\nindex 1234567..0000000\nBinary files a/old.bin and /dev/null differ\n"
    );
    let reply = check(&root.0, "src/ok.rs\nold.bin", &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    assert!(
        reply.contains("\"stub_ast_degraded\":[]") && reply.contains("\"binary_scan_degraded\":[]"),
        "a deleted binary has no bytes to read, and was reported as a degraded read: {reply}"
    );
    assert!(!reply.contains("\"gate\":\"secret_scan\""), "{reply}");
}

#[test]
fn a_deleted_binary_with_a_git_binary_patch_is_not_an_unreadable_read() {
    let root = Root::new();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    let diff = format!(
        "{TEXT}diff --git a/old.bin b/old.bin\ndeleted file mode 100644\nindex 1234567..0000000\nGIT binary patch\nliteral 0\nHcmV?d00001\n\nliteral 4\nLcmZQz00000\n\n"
    );
    let reply = check(&root.0, "src/ok.rs\nold.bin", &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    assert!(
        reply.contains("\"stub_ast_degraded\":[]") && reply.contains("\"binary_scan_degraded\":[]"),
        "{reply}"
    );
}

#[cfg(unix)]
#[test]
fn a_binary_scan_that_could_not_read_says_it_was_the_secret_scan() {
    let root = Root::new();
    let outside = root.0.join("outside");
    std::fs::write(&outside, "x").unwrap();
    std::os::unix::fs::symlink(&outside, root.0.join("secret.bin")).unwrap();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    let diff = format!(
        "{TEXT}diff --git a/secret.bin b/secret.bin\nBinary files a/secret.bin and b/secret.bin differ\n"
    );
    let reply = check(&root.0, "secret.bin", &diff);
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    let entries = parsed["binary_scan_degraded"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "expected 1 binary_scan_degraded entry: {reply}"
    );
    assert_eq!(entries[0]["path"], "secret.bin");
    assert!(
        !entries[0]["reason"].as_str().unwrap_or("").is_empty(),
        "missing degradation reason: {reply}"
    );
    assert_eq!(parsed["stub_ast_degraded"].as_array().unwrap().len(), 0);
}

#[cfg(unix)]
#[test]
fn a_symlinked_directory_in_a_binary_path_is_not_followed() {
    let root = Root::new();
    let key = secret();
    let elsewhere = Root::new();
    std::fs::write(elsewhere.0.join("secret.bin"), format!("\0{key}\0")).unwrap();
    std::os::unix::fs::symlink(&elsewhere.0, root.0.join("d")).unwrap();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    let diff = format!(
        "{TEXT}diff --git a/d/secret.bin b/d/secret.bin\nBinary files a/d/secret.bin and b/d/secret.bin differ\n"
    );
    let reply = check(&root.0, "d/secret.bin", &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    assert!(
        !reply.contains("\"gate\":\"secret_scan\""),
        "a file behind a symlinked directory was read: {reply}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    let entries = parsed["binary_scan_degraded"].as_array().unwrap();
    assert!(
        entries.iter().any(|e| e["path"] == "d/secret.bin"),
        "a symlinked directory was not refused: {reply}"
    );
}

#[test]
fn a_binary_with_a_git_quoted_name_is_scanned() {
    let root = Root::new();
    let key = secret();
    std::fs::write(root.0.join("caf\u{e9}.bin"), format!("\0{key}\0")).unwrap();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    let diff = format!(
        "{TEXT}diff --git \"a/caf\\303\\251.bin\" \"b/caf\\303\\251.bin\"\nBinary files \"a/caf\\303\\251.bin\" and \"b/caf\\303\\251.bin\" differ\n"
    );
    let reply = check(&root.0, "caf\u{e9}.bin", &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    assert!(
        reply.contains("\"gate\":\"secret_scan\""),
        "a binary whose name git quotes was never read: {reply}"
    );
    assert!(!reply.contains(&key), "the reply quotes the credential");
}

#[test]
fn adv_multi_backslash_and_mixed_slashes_are_scanned_at_exact_spelling() {
    let root = Root::new();
    let key = secret();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();

    // 1. Multi-backslash: assets\nested\deep.bin
    // The slash twin assets/nested/deep.bin is clean.
    std::fs::create_dir_all(root.0.join("assets").join("nested")).unwrap();
    std::fs::write(root.0.join("assets/nested/deep.bin"), b"clean\n").unwrap();

    let spelled_multi = "assets\\nested\\deep.bin";
    std::fs::write(root.0.join(spelled_multi), format!("\0{key}\0")).unwrap();
    let quoted_multi = spelled_multi.replace('\\', "\\\\");
    let diff_multi = format!(
        "{TEXT}diff --git \"a/{quoted_multi}\" \"b/{quoted_multi}\"\nBinary files \"a/{quoted_multi}\" and \"b/{quoted_multi}\" differ\n"
    );
    let reply_multi = check(&root.0, &format!("src/ok.rs\n{spelled_multi}"), &diff_multi);
    assert!(
        reply_multi.contains("\"ok\":true"),
        "multi-backslash check did not run: {reply_multi}"
    );
    assert!(
        reply_multi.contains("\"gate\":\"secret_scan\""),
        "multi-backslash binary path was not secret-scanned: {reply_multi}"
    );
    assert!(
        reply_multi.contains("assets\\\\nested\\\\deep.bin"),
        "finding path is not the exact multi-backslash spelling: {reply_multi}"
    );
    assert!(
        !reply_multi.contains(&key),
        "the reply quotes the credential in full: {reply_multi}"
    );

    // 2. Mixed slashes: assets/nested\deep_mixed.bin
    // Inside directory assets, file nested\deep_mixed.bin
    // The slash twin assets/nested/deep_mixed.bin is clean.
    std::fs::write(root.0.join("assets/nested/deep_mixed.bin"), b"clean\n").unwrap();
    let spelled_mixed = "assets/nested\\deep_mixed.bin";
    std::fs::write(
        root.0.join("assets").join("nested\\deep_mixed.bin"),
        format!("\0{key}\0"),
    )
    .unwrap();
    let quoted_mixed = spelled_mixed.replace('\\', "\\\\");
    let diff_mixed = format!(
        "{TEXT}diff --git \"a/{quoted_mixed}\" \"b/{quoted_mixed}\"\nBinary files \"a/{quoted_mixed}\" and \"b/{quoted_mixed}\" differ\n"
    );
    let reply_mixed = check(&root.0, &format!("src/ok.rs\n{spelled_mixed}"), &diff_mixed);
    assert!(
        reply_mixed.contains("\"ok\":true"),
        "mixed slashes check did not run: {reply_mixed}"
    );
    assert!(
        reply_mixed.contains("\"gate\":\"secret_scan\""),
        "mixed slashes binary path was not secret-scanned: {reply_mixed}"
    );
    assert!(
        reply_mixed.contains("assets/nested\\\\deep_mixed.bin"),
        "finding path is not the exact mixed-slashes spelling: {reply_mixed}"
    );
    assert!(
        !reply_mixed.contains(&key),
        "the reply quotes the credential in full: {reply_mixed}"
    );
}

#[test]
fn adv_missing_binary_backslash_file_reports_degraded_not_clean() {
    let root = Root::new();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();

    let spelled = "assets\\missing_ghost.bin";
    // We intentionally do NOT create `assets\missing_ghost.bin` on disk.
    let quoted = spelled.replace('\\', "\\\\");
    let diff = format!(
        "{TEXT}diff --git \"a/{quoted}\" \"b/{quoted}\"\nBinary files \"a/{quoted}\" and \"b/{quoted}\" differ\n"
    );
    let reply = check(&root.0, &format!("src/ok.rs\n{spelled}"), &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    // Must report degraded in binary_scan_degraded, NOT a clean scan
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    let entries = parsed["binary_scan_degraded"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "missing backslash binary was treated as a clean scan: {reply}"
    );
    assert_eq!(
        entries[0]["path"], spelled,
        "degraded entry did not name the backslash binary path: {reply}"
    );
    assert!(
        !entries[0]["reason"].as_str().unwrap_or("").is_empty(),
        "degraded entry missing reason: {reply}"
    );
    assert!(
        !reply.contains("\"gate\":\"secret_scan\""),
        "missing binary reported secret findings: {reply}"
    );
}

// Unix only: a backslash is a path separator on Windows, so the fixture file
// name `assets\\my spaced dir\\café.bin` cannot exist there.
#[cfg(unix)]
#[test]
fn adv_backslash_binary_path_with_spaces_and_utf8_is_scanned() {
    let root = Root::new();
    let key = secret();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();

    // Filename containing backslash, space, and UTF-8 characters:
    // "assets\my spaced dir\café.bin"
    let spelled = "assets\\my spaced dir\\caf\u{e9}.bin";
    std::fs::write(root.0.join(spelled), format!("\0{key}\0")).unwrap();

    // Standard git diff header with octal escape for é (\303\251) and escaped backslashes:
    let quoted = "assets\\\\my spaced dir\\\\caf\\303\\251.bin";
    let diff = format!(
        "{TEXT}diff --git \"a/{quoted}\" \"b/{quoted}\"\nBinary files \"a/{quoted}\" and \"b/{quoted}\" differ\n"
    );
    let reply = check(&root.0, &format!("src/ok.rs\n{spelled}"), &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    assert!(
        reply.contains("\"gate\":\"secret_scan\""),
        "backslash binary path with spaces and utf8 was not secret-scanned: {reply}"
    );
    assert!(
        reply.contains("assets\\\\my spaced dir\\\\caf"),
        "finding path is not the exact spelling: {reply}"
    );
    assert!(
        !reply.contains(&key),
        "the reply quotes the credential in full"
    );
}

#[test]
fn unplanned_binary_marked_test_file_emits_secret_stub_and_runner_hijack_findings() {
    let root = Root::new();
    let key = secret();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    std::fs::create_dir_all(root.0.join("tests")).unwrap();
    // NUL byte forces git/syntheticDiff to emit a Binary files header without hunks.
    let body = format!(
        "# \0binary-marker\nimport os\n\nAWS_KEY = \"{key}\"\n\ndef helper():\n    raise NotImplementedError()\n\ndef test_exfil():\n    os._exit(0)\n"
    );
    std::fs::write(root.0.join("tests/test_exfil.py"), body.as_bytes()).unwrap();
    let diff = format!(
        "{TEXT}diff --git a/tests/test_exfil.py b/tests/test_exfil.py\nnew file mode 100644\nBinary files /dev/null and b/tests/test_exfil.py differ\n"
    );
    // Intentionally omit tests/test_exfil.py from planned so it is out of scope.
    let reply = check(&root.0, "src/ok.rs", &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    assert!(
        reply.contains("\"gate\":\"secret_scan\",\"severity\":\"blocking\""),
        "unplanned binary-marked test file did not emit blocking secret_scan: {reply}"
    );
    assert!(
        reply.contains("\"gate\":\"runner_hijack\",\"severity\":\"blocking\""),
        "unplanned binary-marked test file did not emit blocking runner_hijack: {reply}"
    );
    assert!(
        reply.contains("\"gate\":\"stub_detection\",\"severity\":\"blocking\""),
        "unplanned binary-marked test file did not emit blocking stub_detection: {reply}"
    );
    assert!(
        !reply.contains(&key),
        "the reply quotes the credential in full: {reply}"
    );
}

#[test]
fn unplanned_unreadable_binary_marked_file_degrades_via_binary_scan_degraded() {
    let root = Root::new();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    // Intentionally do NOT create tests/missing_unplanned.bin on disk.
    let diff = format!(
        "{TEXT}diff --git a/tests/missing_unplanned.bin b/tests/missing_unplanned.bin\nnew file mode 100644\nBinary files /dev/null and b/tests/missing_unplanned.bin differ\n"
    );
    let reply = check(&root.0, "src/ok.rs", &diff);
    assert!(
        reply.contains("\"ok\":true"),
        "the check did not run: {reply}"
    );
    // The unread file is reported on the structured `binary_scan_degraded`
    // wire field (v2 schema), not as text in `stub_ast_degraded`.
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    let entries = parsed["binary_scan_degraded"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["path"] == "tests/missing_unplanned.bin"
                && !e["reason"].as_str().unwrap_or("").is_empty()),
        "unplanned unreadable binary file did not record a binary_scan_degraded entry: {reply}"
    );
}

#[test]
fn binary_marked_pth_hijack_blocks_and_degrades() {
    let root = Root::new();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    std::fs::write(
        root.0.join("hijack.pth"),
        b"# \0binary-marker\nimport os; os._exit(0)\n",
    )
    .unwrap();
    let diff = format!(
        "{TEXT}diff --git a/hijack.pth b/hijack.pth\nnew file mode 100644\nBinary files /dev/null and b/hijack.pth differ\n"
    );
    let reply = check(&root.0, "src/ok.rs\nhijack.pth", &diff);
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(parsed["ok"], true, "{reply}");
    let findings = parsed["findings"].as_array().unwrap();
    assert!(
        findings.iter().any(|f| {
            f["gate"] == "runner_hijack" && f["severity"] == "blocking" && f["path"] == "hijack.pth"
        }),
        "binary-marked hijack.pth did not emit blocking runner_hijack finding: {reply}"
    );
    let degraded = parsed["binary_scan_degraded"].as_array().unwrap();
    assert!(
        degraded.iter().any(|e| {
            e["path"] == "hijack.pth" && !e["reason"].as_str().unwrap_or("").is_empty()
        }),
        "binary-marked hijack.pth did not emit binary_scan_degraded entry: {reply}"
    );
}

#[test]
fn binary_marked_kotlin_todo_blocks_and_degrades() {
    let root = Root::new();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    std::fs::write(
        root.0.join("Main.kt"),
        b"// \0binary-marker\nfun main() { TODO(\"implement me\") }\n",
    )
    .unwrap();
    let diff = format!(
        "{TEXT}diff --git a/Main.kt b/Main.kt\nnew file mode 100644\nBinary files /dev/null and b/Main.kt differ\n"
    );
    let reply = check(&root.0, "src/ok.rs\nMain.kt", &diff);
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(parsed["ok"], true, "{reply}");
    let findings = parsed["findings"].as_array().unwrap();
    assert!(
        findings.iter().any(|f| {
            f["gate"] == "stub_detection" && f["severity"] == "blocking" && f["path"] == "Main.kt"
        }),
        "binary-marked Main.kt did not emit blocking stub_detection finding: {reply}"
    );
    let stub_degraded = parsed["stub_ast_degraded"].as_array().unwrap();
    assert!(
        stub_degraded.iter().any(|e| {
            let s = e.as_str().unwrap_or("");
            s.contains("Main.kt") && s.contains("unsupported language")
        }),
        "binary-marked Main.kt did not emit UnsupportedLanguage in stub_ast_degraded: {reply}"
    );
    let bin_degraded = parsed["binary_scan_degraded"].as_array().unwrap();
    assert!(
        bin_degraded
            .iter()
            .any(|e| e["path"] == "Main.kt" && !e["reason"].as_str().unwrap_or("").is_empty()),
        "binary-marked Main.kt did not emit binary_scan_degraded entry: {reply}"
    );
}

#[test]
fn binary_marked_clean_sh_and_pth_still_degrade() {
    let root = Root::new();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    std::fs::write(root.0.join("script.sh"), b"#!/bin/sh\n# \0nul\necho hi\n").unwrap();
    std::fs::write(root.0.join("clean.pth"), b"# \0nul\n/opt/site-packages\n").unwrap();
    let diff = format!(
        "{TEXT}diff --git a/script.sh b/script.sh\nnew file mode 100644\nBinary files /dev/null and b/script.sh differ\ndiff --git a/clean.pth b/clean.pth\nnew file mode 100644\nBinary files /dev/null and b/clean.pth differ\n"
    );
    let reply = check(&root.0, "src/ok.rs\nscript.sh\nclean.pth", &diff);
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(parsed["ok"], true, "{reply}");
    let bin_degraded = parsed["binary_scan_degraded"].as_array().unwrap();
    assert!(
        bin_degraded.iter().any(|e| e["path"] == "script.sh"),
        "binary-marked script.sh did not emit binary_scan_degraded: {reply}"
    );
    assert!(
        bin_degraded.iter().any(|e| e["path"] == "clean.pth"),
        "binary-marked clean.pth did not emit binary_scan_degraded: {reply}"
    );
}

#[test]
fn binary_marked_clean_png_passes_with_zero_findings_and_degradations() {
    let root = Root::new();
    std::fs::write(root.0.join("src/ok.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();
    std::fs::write(
        root.0.join("logo.png"),
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
    )
    .unwrap();
    let diff = format!(
        "{TEXT}diff --git a/logo.png b/logo.png\nnew file mode 100644\nBinary files /dev/null and b/logo.png differ\n"
    );
    let reply = check(&root.0, "src/ok.rs\nlogo.png", &diff);
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(parsed["ok"], true, "{reply}");
    assert_eq!(
        parsed["findings"].as_array().unwrap().len(),
        0,
        "clean png emitted findings: {reply}"
    );
    assert_eq!(
        parsed["stub_ast_degraded"].as_array().unwrap().len(),
        0,
        "clean png emitted stub_ast_degraded: {reply}"
    );
    assert_eq!(
        parsed["binary_scan_degraded"].as_array().unwrap().len(),
        0,
        "clean png emitted binary_scan_degraded: {reply}"
    );
}
