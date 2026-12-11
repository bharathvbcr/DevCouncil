//! Streaming verification (`dcverify check-stream`) v2 protocol tests.

use std::io::Write;
use std::process::{Command, Stdio};

fn dcverify_bin() -> &'static str {
    env!("CARGO_BIN_EXE_dcverify")
}

#[test]
fn check_stream_verifies_100mib_multi_file_diff_in_single_invocation() {
    let mut child = Command::new(dcverify_bin())
        .args(["check-stream"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dcverify check-stream");

    let mut stdin = child.stdin.take().expect("stdin");

    // Stream 52 files of ~2 MiB each (>104 MiB total) in a single pass.
    // Each file stays well under the 4 MiB per-file ceiling.
    let writer = std::thread::spawn(move || {
        let line = format!("+{}\n", "a".repeat(4094)); // 4096 bytes per line
        let lines_per_file = 512; // 2 MiB per file
        let chunk = line.repeat(lines_per_file);
        for i in 0..52 {
            let header = format!(
                "diff --git a/pkg/file_{i:03}.txt b/pkg/file_{i:03}.txt\n\
                 new file mode 100644\n\
                 --- /dev/null\n\
                 +++ b/pkg/file_{i:03}.txt\n\
                 @@ -0,0 +1,{lines_per_file} @@\n"
            );
            stdin.write_all(header.as_bytes()).unwrap();
            stdin.write_all(chunk.as_bytes()).unwrap();
        }
        // Append one final file with a stub marker to verify gates run through EOF.
        let tail = "\
diff --git a/pkg/final.rs b/pkg/final.rs
new file mode 100644
--- /dev/null
+++ b/pkg/final.rs
@@ -0,0 +1,3 @@
+fn finish() {
+    todo!(\"implement finish\")
+}
";
        stdin.write_all(tail.as_bytes()).unwrap();
        stdin.flush().unwrap();
    });

    let output = child.wait_with_output().expect("wait");
    writer.join().expect("writer thread");

    assert!(
        output.status.success(),
        "check-stream failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let v: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
    assert_eq!(v["ok"], true);
    assert_eq!(v["schema_version"], 2);
    assert_eq!(v["scan_complete"], true);
    assert_eq!(v["files_scanned"], 53);
    assert_eq!(v["files_skipped"], serde_json::json!([]));
    let findings = v["findings"].as_array().expect("findings array");
    assert!(
        findings
            .iter()
            .any(|f| f["gate"] == "stub_detection" && f["path"] == "pkg/final.rs"),
        "expected stub_detection finding on pkg/final.rs, got {findings:?}"
    );
}

#[test]
fn check_stream_skips_oversized_file_and_marks_scan_incomplete() {
    let mut child = Command::new(dcverify_bin())
        .args(["check-stream", "--max-file-bytes", "65536"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dcverify check-stream");

    let mut stdin = child.stdin.take().expect("stdin");
    let writer = std::thread::spawn(move || {
        // File 1: small clean file.
        let small1 = "\
diff --git a/src/ok1.txt b/src/ok1.txt
new file mode 100644
--- /dev/null
+++ b/src/ok1.txt
@@ -0,0 +1,2 @@
+hello
+world
";
        stdin.write_all(small1.as_bytes()).unwrap();

        // File 2: oversized (> 64 KiB) section that must be skipped.
        let big_header = "\
diff --git a/src/huge.txt b/src/huge.txt
new file mode 100644
--- /dev/null
+++ b/src/huge.txt
@@ -0,0 +1,200 @@
";
        stdin.write_all(big_header.as_bytes()).unwrap();
        let big_line = format!("+{}\n", "z".repeat(512));
        for _ in 0..200 {
            stdin.write_all(big_line.as_bytes()).unwrap();
        }

        // File 3: small file with a stub, proving scanning continues after a skip.
        let small2 = "\
diff --git a/src/ok2.rs b/src/ok2.rs
new file mode 100644
--- /dev/null
+++ b/src/ok2.rs
@@ -0,0 +1,3 @@
+fn later() {
+    unimplemented!()
+}
";
        stdin.write_all(small2.as_bytes()).unwrap();
        stdin.flush().unwrap();
    });

    let output = child.wait_with_output().expect("wait");
    writer.join().expect("writer");

    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
    assert_eq!(v["ok"], true);
    assert_eq!(v["schema_version"], 2);
    assert_eq!(v["scan_complete"], false);
    assert_eq!(v["files_scanned"], 2);
    assert_eq!(v["files_skipped"], serde_json::json!(["src/huge.txt"]));
    let findings = v["findings"].as_array().expect("findings array");
    assert!(
        findings
            .iter()
            .any(|f| f["gate"] == "stub_detection" && f["path"] == "src/ok2.rs"),
        "expected stub finding on trailing file src/ok2.rs, got {findings:?}"
    );
}
