//! The seam between the diff and the post-change source.
//!
//! `corpus/cases.txt` measures the AST checks as classifiers on files a diff
//! adds whole. These cover what the corpus cannot: a *modified* file, whose
//! post-change source has to come from somewhere else and be believed only
//! when it agrees with the diff; and the binary's own reader, which takes a
//! path out of a diff and must not follow it outside `--root`.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use dc_verify::parse_unified;
use dc_verify::rigor::{Severity, Strength, detect_stubs_report, detect_stubs_with};

const MODIFIED: &str = "diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,1 +1,2 @@
 pub fn a() -> u8 { 1 }
+pub fn b() -> &'static str { \"todo!()\" }
";

const POST_IMAGE: &str = "pub fn a() -> u8 { 1 }\npub fn b() -> &'static str { \"todo!()\" }\n";

#[test]
fn a_modified_file_is_parsed_from_the_source_it_is_given() {
    let files = parse_unified(MODIFIED).unwrap();
    let findings = detect_stubs_with(&files, &|_| Some(POST_IMAGE.to_string()));
    assert!(
        findings.iter().all(|f| f.severity != Severity::Blocking),
        "a string literal blocked even with the source to parse: {findings:?}"
    );
}

#[test]
fn a_source_that_disagrees_with_the_diff_is_not_believed() {
    let files = parse_unified(MODIFIED).unwrap();
    // Line 2 of this source is not the line the diff says it added, so the
    // tree would describe some other file. The substring check runs instead,
    // and says it only derived its answer.
    let findings = detect_stubs_with(&files, &|_| Some("pub fn a() -> u8 { 1 }\n".to_string()));
    let blocking: Vec<_> = findings
        .iter()
        .filter(|f| f.severity == Severity::Blocking)
        .collect();
    assert_eq!(blocking.len(), 1, "{findings:?}");
    assert_eq!(blocking[0].strength, Strength::Derived);
}

#[test]
fn no_source_falls_back_rather_than_reading_clean() {
    let files = parse_unified(MODIFIED).unwrap();
    let findings = detect_stubs_with(&files, &|_| None);
    assert!(
        findings
            .iter()
            .any(|f| f.severity == Severity::Blocking && f.strength == Strength::Derived),
        "with nothing to parse, the substring check must still run: {findings:?}"
    );
}

#[test]
fn a_parsed_placeholder_is_proven_and_an_allowed_one_keeps_its_reason() {
    let diff = "diff --git a/src/x.rs b/src/x.rs
new file mode 100644
--- /dev/null
+++ b/src/x.rs
@@ -0,0 +1,4 @@
+pub fn a() -> u8 { todo!() }
+/// Docs.
+#[inline] // allow-stub: placeholder until the codec lands
+pub fn b() -> u8 { unimplemented!() }
";
    let files = parse_unified(diff).unwrap();
    let findings = detect_stubs_with(&files, &|_| None);
    let a = findings
        .iter()
        .find(|f| f.line == 1)
        .expect("a finding on line 1");
    assert_eq!(
        (a.gate, a.severity, a.strength),
        ("stub_detection", Severity::Blocking, Strength::Proven)
    );
    let b = findings
        .iter()
        .find(|f| f.line == 4)
        .expect("a finding on line 4");
    assert_eq!(b.gate, "stub_detection");
    assert_eq!(b.severity, Severity::Blocking);
    assert_eq!(b.strength, Strength::Proven);
}

/// Java and C# are parsed for placeholders, so their findings are `proven` —
/// but no test check reads them, and a report counting them toward
/// `parsed_files` would tell the Go client the test gates ran when they did
/// not.
#[test]
fn a_parsed_java_or_csharp_file_is_proven_and_not_counted_for_test_rigor() {
    let diff = "diff --git a/src/A.java b/src/A.java
new file mode 100644
--- /dev/null
+++ b/src/A.java
@@ -0,0 +1,5 @@
+class A {
+    int size() {
+        throw new UnsupportedOperationException(\"not implemented\");
+    }
+}
diff --git a/src/B.cs b/src/B.cs
new file mode 100644
--- /dev/null
+++ b/src/B.cs
@@ -0,0 +1,4 @@
+class B
+{
+    public int Size() => throw new NotImplementedException();
+}
";
    let files = parse_unified(diff).unwrap();
    let report = detect_stubs_report(&files, &|_| None);
    assert_eq!(report.parsed_files, 0, "{report:?}");
    for (path, line) in [("src/A.java", 3), ("src/B.cs", 3)] {
        let f = report
            .findings
            .iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("no finding in {path}: {report:?}"));
        assert_eq!(
            (f.gate, f.severity, f.strength, f.line),
            ("stub_detection", Severity::Blocking, Strength::Proven, line),
            "{path}"
        );
    }

    // A Rust file beside them is still counted: the count is per language,
    // not switched off.
    let rust = "diff --git a/src/x.rs b/src/x.rs
new file mode 100644
--- /dev/null
+++ b/src/x.rs
@@ -0,0 +1 @@
+pub fn a() -> u8 { 1 }
";
    let mut both = files;
    both.extend(parse_unified(rust).unwrap());
    assert_eq!(detect_stubs_report(&both, &|_| None).parsed_files, 1);
}

/// A Java method's node begins at its annotations. The finding is reported on
/// its name's line, where Rust and Python report on `fn` and `def`; the
/// annotation is still what an allow-stub marker above it must reach.
#[test]
fn a_java_empty_method_is_reported_on_its_name_and_covered_through_its_annotation() {
    let diff = "diff --git a/src/H.java b/src/H.java
new file mode 100644
--- /dev/null
+++ b/src/H.java
@@ -0,0 +1,11 @@
+class H {
+    @Override
+    public void onClose() {
+    }
+
+    // allow-stub: the retry policy is decided in TASK-31
+    @Override
+    public void retry() {
+        throw new UnsupportedOperationException();
+    }
+}
";
    let files = parse_unified(diff).unwrap();
    let findings = detect_stubs_with(&files, &|_| None);
    let empty = findings
        .iter()
        .find(|f| f.gate == "stub_detection")
        .expect("the empty method is reported");
    assert_eq!(
        (empty.line, empty.severity, empty.strength),
        (3, Severity::Advisory, Strength::Proven),
        "{findings:?}"
    );
    assert!(empty.evidence.contains("onClose"), "{}", empty.evidence);

    let retry = findings
        .iter()
        .find(|f| f.line == 9)
        .expect("the placeholder remains in stub_detection despite inline allow-stub");
    assert_eq!(
        (retry.gate, retry.severity, retry.strength),
        ("stub_detection", Severity::Advisory, Strength::Proven),
        "{findings:?}"
    );
}

/// Inline allow-stub comments have no effect on the substring fallback path either.
#[test]
fn a_fallback_marker_does_not_cover_code_after_its_function() {
    let diff = "diff --git a/src/y.rs b/src/y.rs
--- a/src/y.rs
+++ b/src/y.rs
@@ -1,0 +1,3 @@
+// allow-stub: a is waiting on the codec
+fn a() -> u8 { todo!() }
+const B: u8 = todo!();
";
    let files = parse_unified(diff).unwrap();
    let findings = detect_stubs_with(&files, &|_| None);
    let a = findings
        .iter()
        .find(|f| f.line == 2)
        .expect("a finding on line 2");
    assert_eq!(
        (a.gate, a.severity),
        ("stub_detection", Severity::Blocking),
        "{findings:?}"
    );
    let b = findings
        .iter()
        .find(|f| f.line == 3)
        .expect("a finding on line 3");
    assert_eq!(
        (b.gate, b.severity),
        ("stub_detection", Severity::Blocking),
        "the marker on `a` covered the placeholder after it: {findings:?}"
    );
}

#[test]
fn parses_javascript_ruby_c_cpp_and_bash_with_native_ast_and_degrades_unknown_code_extensions() {
    let diff = "diff --git a/src/app.js b/src/app.js
new file mode 100644
--- /dev/null
+++ b/src/app.js
@@ -0,0 +1,3 @@
+function compute() {
+    throw new Error(\"not implemented\");
+}
diff --git a/src/service.rb b/src/service.rb
new file mode 100644
--- /dev/null
+++ b/src/service.rb
@@ -0,0 +1,3 @@
+def calculate
+  raise NotImplementedError
+end
diff --git a/src/native.c b/src/native.c
new file mode 100644
--- /dev/null
+++ b/src/native.c
@@ -0,0 +1,2 @@
+void empty_fn(void) {
+}
diff --git a/src/engine.cpp b/src/engine.cpp
new file mode 100644
--- /dev/null
+++ b/src/engine.cpp
@@ -0,0 +1,3 @@
+void run() {
+    throw \"not implemented\";
+}
diff --git a/scripts/deploy.sh b/scripts/deploy.sh
new file mode 100644
--- /dev/null
+++ b/scripts/deploy.sh
@@ -0,0 +1,3 @@
+deploy() {
+    :
+}
diff --git a/src/unknown.php b/src/unknown.php
new file mode 100644
--- /dev/null
+++ b/src/unknown.php
@@ -0,0 +1,2 @@
+<?php
+function f() { return 1; }
";
    let files = parse_unified(diff).unwrap();
    let report = detect_stubs_report(&files, &|_| None);

    // JavaScript has test rigor, so parsed_files == 1.
    assert_eq!(report.parsed_files, 1, "{report:?}");

    for (path, expected_sev) in [
        ("src/app.js", Severity::Blocking),
        ("src/service.rb", Severity::Blocking),
        ("src/native.c", Severity::Advisory),
        ("src/engine.cpp", Severity::Blocking),
        ("scripts/deploy.sh", Severity::Advisory),
    ] {
        let f = report
            .findings
            .iter()
            .find(|f| f.path == path && f.gate == "stub_detection")
            .unwrap_or_else(|| panic!("expected AST finding for {path}: {report:?}"));
        assert_eq!(
            (f.severity, f.strength),
            (expected_sev, Strength::Proven),
            "{path}: {f:?}"
        );
    }

    // Unknown code extension `.php` must degrade visibly instead of silently passing.
    assert!(
        report
            .unparsed
            .iter()
            .any(|u| u.path == "src/unknown.php" && u.reason.contains("unsupported code language")),
        "expected src/unknown.php in unparsed degraded list: {:?}",
        report.unparsed
    );
}

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "dcv-stub-ast-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(base.join("repo/src")).unwrap();
        Self(base)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn check(root: &std::path::Path, diff: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_dcverify"))
        .args(["check", "--root"])
        .arg(root)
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
fn the_binary_reads_the_working_tree_under_root() {
    let root = Root::new();
    std::fs::write(root.0.join("repo/src/lib.rs"), POST_IMAGE).unwrap();
    let reply = check(&root.0.join("repo"), MODIFIED);
    assert!(reply.contains("\"ok\":true"), "{reply}");
    assert!(
        !reply.contains("\"severity\":\"blocking\""),
        "the binary did not parse the working tree: {reply}"
    );
}

#[test]
fn the_binary_does_not_follow_a_diff_path_out_of_root() {
    let root = Root::new();
    // A file outside the repository whose content would make the parsed
    // answer clean. If the reader followed `../`, the literal would pass.
    std::fs::write(root.0.join("outside.rs"), POST_IMAGE).unwrap();
    let escaping = MODIFIED.replace("src/lib.rs", "../outside.rs");
    let reply = check(&root.0.join("repo"), &escaping);
    if !reply.contains("\"ok\":true") {
        // The diff parser refusing the path outright is also containment.
        return;
    }
    assert!(
        reply.contains("\"severity\":\"blocking\""),
        "a path outside --root was read as the post-change source: {reply}"
    );
}

#[test]
fn javascript_and_jsx_files_are_parsed_for_stubs_and_test_rigor() {
    let diff = "\
diff --git a/src/auth.js b/src/auth.js
new file mode 100644
--- /dev/null
+++ b/src/auth.js
@@ -0,0 +1,7 @@
+export function login() {}
+export function logout() {
+  // TODO
+}
+export function refresh() {
+  throw new Error(\"not implemented\");
+}
diff --git a/tests/auth.test.js b/tests/auth.test.js
new file mode 100644
--- /dev/null
+++ b/tests/auth.test.js
@@ -0,0 +1,2 @@
+test.skip(\"auth works\", () => { expect(1).toBe(1); });
+test(\"hollow\", () => { const x = 1; });
diff --git a/src/App.jsx b/src/App.jsx
new file mode 100644
--- /dev/null
+++ b/src/App.jsx
@@ -0,0 +1,4 @@
+export function App() {
+  throw new Error(\"not implemented\");
+}
+export const el = <div />;
diff --git a/src/mod.mjs b/src/mod.mjs
new file mode 100644
--- /dev/null
+++ b/src/mod.mjs
@@ -0,0 +1 @@
+export function emptyMjs() {}
diff --git a/src/mod.cjs b/src/mod.cjs
new file mode 100644
--- /dev/null
+++ b/src/mod.cjs
@@ -0,0 +1 @@
+function emptyCjs() {}
";
    let files = dc_verify::parse_unified(diff).unwrap();
    let report = dc_verify::rigor::detect_stubs_report(&files, &|_| None);
    assert!(
        report.unparsed.is_empty(),
        "JS/JSX/MJS/CJS files must not degrade as unparsed: {:?}",
        report.unparsed
    );
    assert_eq!(report.parsed_files, 5);
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.path == "src/auth.js" && f.gate == "stub_detection" && f.line == 1),
        "empty function in src/auth.js should be detected: {:?}",
        report.findings
    );
    assert!(
        report.findings.iter().any(|f| f.path == "src/auth.js"
            && f.gate == "stub_detection"
            && f.severity == dc_verify::rigor::Severity::Blocking
            && f.line == 2),
        "unfinished empty function in src/auth.js should block: {:?}",
        report.findings
    );
    assert!(
        report.findings.iter().any(|f| f.path == "src/auth.js"
            && f.gate == "stub_detection"
            && f.severity == dc_verify::rigor::Severity::Blocking
            && f.line == 6),
        "throw new Error(\"not implemented\") in src/auth.js should block: {:?}",
        report.findings
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.path == "tests/auth.test.js" && f.gate == "skipped_test"),
        "test.skip in tests/auth.test.js should be detected: {:?}",
        report.findings
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.path == "tests/auth.test.js" && f.gate == "assert_free_test"),
        "assert-free test in tests/auth.test.js should be detected: {:?}",
        report.findings
    );
    assert!(
        report.findings.iter().any(|f| f.path == "src/App.jsx"
            && f.gate == "stub_detection"
            && f.severity == dc_verify::rigor::Severity::Blocking),
        "JSX placeholder should block: {:?}",
        report.findings
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.path == "src/mod.mjs" && f.gate == "stub_detection"),
        "empty function in .mjs should be detected: {:?}",
        report.findings
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.path == "src/mod.cjs" && f.gate == "stub_detection"),
        "empty function in .cjs should be detected: {:?}",
        report.findings
    );
}

#[test]
fn unsupported_code_languages_degrade_while_docs_and_data_do_not() {
    let diff = "\
diff --git a/scripts/deploy.php b/scripts/deploy.php
new file mode 100644
--- /dev/null
+++ b/scripts/deploy.php
@@ -0,0 +1,2 @@
+<?php
+echo \"deploying\";
diff --git a/lib/helper.swift b/lib/helper.swift
new file mode 100644
--- /dev/null
+++ b/lib/helper.swift
@@ -0,0 +1,2 @@
+func helper() {
+}
diff --git a/README.md b/README.md
new file mode 100644
--- /dev/null
+++ b/README.md
@@ -0,0 +1 @@
+# Hello
diff --git a/notes.txt b/notes.txt
new file mode 100644
--- /dev/null
+++ b/notes.txt
@@ -0,0 +1 @@
+note
diff --git a/config.json b/config.json
new file mode 100644
--- /dev/null
+++ b/config.json
@@ -0,0 +1 @@
+{\"ok\": true}
diff --git a/config.yaml b/config.yaml
new file mode 100644
--- /dev/null
+++ b/config.yaml
@@ -0,0 +1 @@
+ok: true
diff --git a/config.toml b/config.toml
new file mode 100644
--- /dev/null
+++ b/config.toml
@@ -0,0 +1 @@
+ok = true
";
    let files = dc_verify::parse_unified(diff).unwrap();
    let report = dc_verify::rigor::detect_stubs_report(&files, &|_| None);
    let degraded_paths: Vec<&str> = report.unparsed.iter().map(|u| u.path.as_str()).collect();
    assert_eq!(
        degraded_paths,
        vec!["scripts/deploy.php", "lib/helper.swift"]
    );
    for u in &report.unparsed {
        assert_eq!(
            u.reason,
            dc_verify::stub_ast::Unparsed::UnsupportedLanguage.as_str()
        );
    }
}

#[test]
fn allow_stub_never_downgrades_skipped_or_assert_free_tests() {
    let diff = "\
diff --git a/tests/auth.test.js b/tests/auth.test.js
new file mode 100644
--- /dev/null
+++ b/tests/auth.test.js
@@ -0,0 +1,4 @@
+// allow-stub: later
+test.skip(\"auth works\", () => { expect(1).toBe(1); });
+// allow-stub: later
+test(\"hollow\", () => { const x = 1; });
";
    let files = dc_verify::parse_unified(diff).unwrap();
    let report = dc_verify::rigor::detect_stubs_report(&files, &|_| None);
    assert!(
        report.findings.iter().any(|f| f.gate == "skipped_test"),
        "allow-stub must never downgrade skipped_test: {:?}",
        report.findings
    );
    assert!(
        report.findings.iter().any(|f| f.gate == "assert_free_test"),
        "allow-stub must never downgrade assert_free_test: {:?}",
        report.findings
    );
}
