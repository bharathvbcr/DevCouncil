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
use dc_verify::rigor::{
    GATE_STUB_ALLOWED, Severity, Strength, detect_stubs_report, detect_stubs_with,
};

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
    assert_eq!(b.gate, GATE_STUB_ALLOWED);
    assert_eq!(b.severity, Severity::Advisory);
    assert!(
        b.message.contains("placeholder until the codec lands"),
        "{}",
        b.message
    );
}

/// Java and C# are parsed for placeholders and test-rigor checks, so their
/// findings are `proven` and each parsed file increments `parsed_files`.
#[test]
fn a_parsed_java_or_csharp_file_is_proven_and_counted_for_test_rigor() {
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
    assert_eq!(report.parsed_files, 2, "{report:?}");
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

    // A Rust file beside them is also counted.
    let rust = "diff --git a/src/x.rs b/src/x.rs
new file mode 100644
--- /dev/null
+++ b/src/x.rs
@@ -0,0 +1 @@
+pub fn a() -> u8 { 1 }
";
    let mut both = files;
    both.extend(parse_unified(rust).unwrap());
    assert_eq!(detect_stubs_report(&both, &|_| None).parsed_files, 3);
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

    let allowed = findings
        .iter()
        .find(|f| f.gate == GATE_STUB_ALLOWED)
        .expect("the covered placeholder is recorded");
    assert_eq!(allowed.line, 9, "{findings:?}");
    assert!(allowed.message.contains("TASK-31"), "{}", allowed.message);
    assert_eq!(findings.len(), 2, "{findings:?}");
}

/// In the substring fallback a marker on one function must not reach code
/// that follows it at the same depth: the covering declaration has to be less
/// indented than the placeholder.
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
    assert_eq!(a.gate, GATE_STUB_ALLOWED, "{findings:?}");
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
diff --git a/scripts/deploy.sh b/scripts/deploy.sh
new file mode 100644
--- /dev/null
+++ b/scripts/deploy.sh
@@ -0,0 +1,2 @@
+#!/usr/bin/env bash
+echo \"deploying\"
diff --git a/lib/helper.rb b/lib/helper.rb
new file mode 100644
--- /dev/null
+++ b/lib/helper.rb
@@ -0,0 +1,2 @@
+def helper
+end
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
    assert_eq!(degraded_paths, vec!["scripts/deploy.sh", "lib/helper.rb"]);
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

#[test]
fn java_test_rigor_detects_skipped_and_assert_free_tests_with_negative_controls() {
    let diff = "\
diff --git a/src/test/java/com/example/OrderTest.java b/src/test/java/com/example/OrderTest.java
new file mode 100644
--- /dev/null
+++ b/src/test/java/com/example/OrderTest.java
@@ -0,0 +1,70 @@
+import org.junit.jupiter.api.Assertions;
+import org.junit.jupiter.api.Assumptions;
+import org.junit.jupiter.api.Disabled;
+import org.junit.jupiter.api.Test;
+import org.junit.jupiter.api.condition.DisabledOnOs;
+import org.junit.jupiter.api.condition.EnabledIf;
+import org.junit.jupiter.api.condition.OS;
+import org.mockito.Mockito;
+
+class OrderTest {
+    @Disabled(\"flaky\")
+    @Test
+    void skippedWithDisabled() {
+        Assertions.assertEquals(1, 1);
+    }
+
+    @org.junit.Ignore
+    @Test
+    void skippedWithIgnore() {
+        Assertions.assertTrue(true);
+    }
+
+    @Test(enabled = false)
+    void skippedWithTestNgEnabledFalse() {
+        Assertions.assertEquals(2, 2);
+    }
+
+    @Test
+    void skippedWithAbort() {
+        Assumptions.abort(\"not ready\");
+        Assertions.assertTrue(true);
+    }
+
+    @Test
+    void skippedWithAssumeFalse() {
+        Assume.assumeTrue(false);
+        Assertions.assertTrue(true);
+    }
+
+    @Test
+    void assertFreeMethod() {
+        int x = 1 + 1;
+    }
+
+    @Test
+    void emptyTestMethod() {
+    }
+
+    @DisabledOnOs(OS.WINDOWS)
+    @EnabledIf(\"isReady\")
+    @Test
+    void conditionalSkipWithAssertion() {
+        Assertions.assertEquals(1, 1);
+    }
+
+    @Test
+    void assertsWithMockitoVerify() {
+        Mockito.verify(service).save();
+    }
+
+    @Test(expected = IllegalArgumentException.class)
+    void expectedExceptionTest() {
+        service.validate(null);
+    }
+
+    @Test
+    void assertsWithJavaAssert() {
+        assert 1 == 1;
+    }
+}
";
    let files = parse_unified(diff).unwrap();
    let report = detect_stubs_report(&files, &|_| None);
    assert_eq!(report.parsed_files, 1, "{report:?}");
    assert!(report.unparsed.is_empty(), "{report:?}");

    let skipped: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.gate == "skipped_test")
        .collect();
    assert_eq!(
        skipped.len(),
        5,
        "expected 5 unconditional Java skips, got {skipped:?}"
    );
    for f in &skipped {
        assert_eq!(f.severity, Severity::Advisory, "{f:?}");
        assert_eq!(f.strength, Strength::Proven, "{f:?}");
    }

    let assert_free: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.gate == "assert_free_test")
        .collect();
    assert_eq!(
        assert_free.len(),
        2,
        "expected 2 assert-free Java tests (assertFreeMethod + emptyTestMethod), got {assert_free:?}"
    );
    for f in &assert_free {
        assert_eq!(f.severity, Severity::Advisory, "{f:?}");
        assert_eq!(f.strength, Strength::Derived, "{f:?}");
    }

    // Empty test method must report assert_free_test only, never stub_detection.
    assert!(
        report.findings.iter().all(|f| f.gate != "stub_detection"),
        "empty Java test method must not duplicate stub_detection: {:?}",
        report.findings
    );
}

#[test]
fn csharp_test_rigor_detects_skipped_and_assert_free_tests_with_negative_controls() {
    let diff = "\
diff --git a/tests/OrderTests.cs b/tests/OrderTests.cs
new file mode 100644
--- /dev/null
+++ b/tests/OrderTests.cs
@@ -0,0 +1,73 @@
+using Xunit;
+
+public class OrderTests
+{
+    [Fact(Skip = \"later\")]
+    public void SkippedFact()
+    {
+        Assert.Equal(1, 1);
+    }
+
+    [Theory(Skip = \"later\")]
+    public void SkippedTheory(int x)
+    {
+        Assert.True(x > 0);
+    }
+
+    [Test]
+    [Ignore(\"not yet\")]
+    public void IgnoredNUnitTest()
+    {
+        Assert.AreEqual(1, 1);
+    }
+
+    [Test]
+    [Explicit]
+    public void ExplicitNUnitTest()
+    {
+        Assert.IsTrue(true);
+    }
+
+    [Test]
+    public void LeadingAssertIgnore()
+    {
+        Assert.Ignore(\"later\");
+    }
+
+    [TestMethod]
+    public void LeadingAssertInconclusive()
+    {
+        Assert.Inconclusive(\"later\");
+    }
+
+    [Fact]
+    public void AssertFreeFact()
+    {
+        var x = 1 + 1;
+    }
+
+    [Fact]
+    public void EmptyFact()
+    {
+    }
+
+    [Fact]
+    public void AssertsWithXunit()
+    {
+        Assert.Equal(2, 1 + 1);
+    }
+
+    [Fact]
+    public void AssertsWithFluentAssertions()
+    {
+        var result = 2;
+        result.Should().Be(2);
+    }
+
+    [TestMethod]
+    [ExpectedException(typeof(System.ArgumentException))]
+    public void ExpectedExceptionTest()
+    {
+        Validate(null);
+    }
+}
";
    let files = parse_unified(diff).unwrap();
    let report = detect_stubs_report(&files, &|_| None);
    assert_eq!(report.parsed_files, 1, "{report:?}");
    assert!(report.unparsed.is_empty(), "{report:?}");

    let skipped: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.gate == "skipped_test")
        .collect();
    assert_eq!(
        skipped.len(),
        6,
        "expected 6 unconditional C# skips, got {skipped:?}"
    );
    for f in &skipped {
        assert_eq!(f.severity, Severity::Advisory, "{f:?}");
        assert_eq!(f.strength, Strength::Proven, "{f:?}");
    }

    let assert_free: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.gate == "assert_free_test")
        .collect();
    assert_eq!(
        assert_free.len(),
        2,
        "expected 2 assert-free C# tests (AssertFreeFact + EmptyFact), got {assert_free:?}"
    );
    for f in &assert_free {
        assert_eq!(f.severity, Severity::Advisory, "{f:?}");
        assert_eq!(f.strength, Strength::Derived, "{f:?}");
    }

    // Empty test method must report assert_free_test only, never stub_detection.
    assert!(
        report.findings.iter().all(|f| f.gate != "stub_detection"),
        "empty C# test method must not duplicate stub_detection: {:?}",
        report.findings
    );
}
