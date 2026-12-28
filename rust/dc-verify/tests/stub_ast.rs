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
        assert_eq!(f.severity, Severity::Blocking, "{f:?}");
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
        assert_eq!(f.severity, Severity::Blocking, "{f:?}");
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
        assert_eq!(f.severity, Severity::Blocking, "{f:?}");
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
        assert_eq!(f.severity, Severity::Blocking, "{f:?}");
        assert_eq!(f.strength, Strength::Derived, "{f:?}");
    }

    // Empty test method must report assert_free_test only, never stub_detection.
    assert!(
        report.findings.iter().all(|f| f.gate != "stub_detection"),
        "empty C# test method must not duplicate stub_detection: {:?}",
        report.findings
    );
}

/// Every `stub_detection` finding on `source` added whole at `path`, as
/// `(line, severity)`. Goes through the path, since that is what tells a `.pyi`
/// file from a `.py` one, and refuses a file the tree did not read: a fallback
/// answer would make every "clean" below vacuous.
fn stubs_in(path: &str, source: &str) -> Vec<(u32, Severity)> {
    let lines: Vec<&str> = source.lines().collect();
    let mut diff = format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    );
    for line in &lines {
        diff.push('+');
        diff.push_str(line);
        diff.push('\n');
    }
    let report = detect_stubs_report(&parse_unified(&diff).unwrap(), &|_| None);
    assert_eq!(report.parsed_files, 1, "{path} was not parsed:\n{source}");
    report
        .findings
        .iter()
        .filter(|f| f.gate == "stub_detection" && f.strength == Strength::Proven)
        .map(|f| (f.line, f.severity))
        .collect()
}

fn assert_stubs(path: &str, cases: &[(&str, &[(u32, Severity)])]) {
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|(source, expected)| {
            let got = stubs_in(path, source);
            (got != *expected)
                .then(|| format!("expected {expected:?}, got {got:?} for:\n{source}\n"))
        })
        .collect();
    assert!(wrong.is_empty(), "{path}\n{}", wrong.join("\n"));
}

const ADVISORY: Severity = Severity::Advisory;
const BLOCKING: Severity = Severity::Blocking;

#[test]
fn python_bodies_of_only_pass_ellipsis_and_docstring_are_empty() {
    assert_stubs(
        "app/x.py",
        &[
            ("def f():\n    pass\n", &[(1, ADVISORY)]),
            ("def f():\n    \"\"\"Doc.\"\"\"\n", &[(1, ADVISORY)]),
            ("def f(): 'one' 'two'\n", &[(1, ADVISORY)]),
            ("def f(): ...\n", &[(1, ADVISORY)]),
            (
                "async def f():\n    \"\"\"Doc.\"\"\"\n    ...\n",
                &[(1, ADVISORY)],
            ),
            ("def f():\n    pass\n    ...\n    pass\n", &[(1, ADVISORY)]),
            (
                "class A:\n    @property\n    def f(self): ...\n",
                &[(3, ADVISORY)],
            ),
        ],
    );
}

/// The grammar hangs a comment above the first statement on the function, not
/// on its body, so `pass` had the same hole as the bodies it now shares a rule
/// with.
#[test]
fn a_comment_anywhere_in_a_python_body_marks_it_unfinished() {
    for body in ["pass", "...", "\"\"\"Doc.\"\"\""] {
        for source in [
            format!("def f():\n    # TODO: write it\n    {body}\n"),
            format!("def f(\n    x,\n):\n    # TODO: write it\n    {body}\n"),
            format!("def f():\n    # Why it exists.\n    # TODO\n    {body}\n"),
            format!("def f():\n    {body}  # FIXME\n"),
            format!("def f():\n    {body}\n    # TODO\n\n\nX = 1\n"),
        ] {
            assert_stubs("app/x.py", &[(&source, &[(1, BLOCKING)])]);
        }
        // A note on the code around the function is not one on its body, and
        // neither is one that ends the signature's own line.
        for (source, line) in [
            (
                format!("# TODO: rename\ndef f():\n    {body}\n\n\n# TODO: more\nX = 1\n"),
                2,
            ),
            (format!("def f(x):  # TODO: rename\n    {body}\n"), 1),
            (
                format!("def f(x):  # type: ignore  # TODO: annotate x\n    {body}\n"),
                1,
            ),
            (
                format!("def f(\n    x,  # TODO: annotate\n):  # TODO: rename\n    {body}\n"),
                1,
            ),
            (
                format!("def f(x):  # TODO: rename\n    # Nothing to do.\n    {body}\n"),
                1,
            ),
        ] {
            assert_stubs("app/x.py", &[(&source, &[(line, ADVISORY)])]);
        }
    }
}

/// A docstring says what the function is for, in words a finished one uses too
/// (`logging.NullHandler.handle` is documented as `"""Stub."""`). Only a
/// comment marks a body unfinished, whether or not a `pass` follows.
#[test]
fn a_marker_word_in_a_docstring_does_not_block() {
    assert_stubs(
        "app/x.py",
        &[
            ("def f():\n    \"\"\"Stub.\"\"\"\n", &[(1, ADVISORY)]),
            (
                "def f():\n    \"\"\"TODO: write this.\"\"\"\n",
                &[(1, ADVISORY)],
            ),
            (
                "def f():\n    \"\"\"TODO: write this.\"\"\"\n    pass\n",
                &[(1, ADVISORY)],
            ),
        ],
    );
}

/// The block never runs, so what it holds are signatures for a type checker.
/// Its `else` is the code that does run.
#[test]
fn python_declarations_for_a_type_checker_are_not_empty() {
    assert_stubs(
        "app/x.py",
        &[
            (
                "class M:\n    if TYPE_CHECKING:\n        def f(self, x: int) -> None: ...\n",
                &[],
            ),
            (
                "if typing.TYPE_CHECKING:\n    class M:\n        @property\n        def f(self): ...\n        def g(self):\n            \"\"\"Doc.\"\"\"\n    def h(): pass\n",
                &[],
            ),
            (
                "if OLD:\n    X = 1\nelif (TYPE_CHECKING):\n    def f(): ...\n",
                &[],
            ),
            (
                "if TYPE_CHECKING:\n    def a(): ...\n    if t.TYPE_CHECKING:\n        def b(): ...\n    def c(): ...\ndef d(): ...\n",
                &[(6, ADVISORY)],
            ),
            (
                "if TYPE_CHECKING:\n    def f(): ...\nelse:\n    def f(): ...\n",
                &[(4, ADVISORY)],
            ),
            // The branches after a block do not end what is known about it.
            (
                "if TYPE_CHECKING:\n    def a(): ...\nelse:\n    if TYPE_CHECKING:\n        def b(): ...\n",
                &[],
            ),
            (
                "if TYPE_CHECKING:\n    def a(): ...\nelif TYPE_CHECKING:\n    def b(): ...\nelse:\n    def c(): ...\n",
                &[(6, ADVISORY)],
            ),
            (
                "if TYPE_CHECKING:\n    import a\nelif NEW:\n    def f(): ...\n",
                &[(4, ADVISORY)],
            ),
            (
                "if not TYPE_CHECKING:\n    def f(): ...\n",
                &[(2, ADVISORY)],
            ),
            (
                "if TYPE_CHECKING or DEBUG:\n    def f(): ...\n",
                &[(2, ADVISORY)],
            ),
            ("if MY_TYPE_CHECKING:\n    def f(): ...\n", &[(2, ADVISORY)]),
            (
                "if TYPE_CHECKING:\n    def f():\n        raise NotImplementedError\n",
                &[(3, BLOCKING)],
            ),
        ],
    );
}

#[test]
fn python_functions_that_do_something_are_not_empty() {
    assert_stubs(
        "app/x.py",
        &[
            ("def f():\n    return None\n", &[]),
            ("def f():\n    \"\"\"Doc.\"\"\"\n    yield\n", &[]),
            ("def f(x):\n    if x:\n        pass\n", &[]),
            ("def f(x):\n    x[...]\n", &[]),
            ("def f():\n    ...\n    return 1\n", &[]),
            ("class A: ...\n", &[]),
        ],
    );
}

#[test]
fn python_signatures_with_nowhere_to_put_a_body_are_not_empty() {
    assert_stubs(
        "app/x.py",
        &[
            ("class P(Protocol):\n    def f(self): ...\n", &[]),
            ("class P(typing.Protocol):\n    def f(self): pass\n", &[]),
            (
                "class P(Protocol[T]):\n    def f(self):\n        \"\"\"Doc.\"\"\"\n",
                &[],
            ),
            (
                "class P(Sized, te.Protocol[K, V], metaclass=M):\n    @property\n    def f(self): ...\n",
                &[],
            ),
            (
                "class P(Protocol):\n    if NEW:\n        def f(self): ...\n",
                &[],
            ),
            ("@overload\ndef f(x): ...\n", &[]),
            ("@overload # one\ndef f(x): ...\n", &[]),
            ("@typing.overload\ndef f(x): ...\n", &[]),
            (
                "class A(ABC):\n    @property\n    @abc.abstractmethod\n    def f(self): ...\n",
                &[],
            ),
        ],
    );
    assert_stubs(
        "app/x.pyi",
        &[
            ("def f() -> int: ...\n", &[]),
            (
                "class A:\n    def f(self) -> int:\n        \"\"\"Doc.\"\"\"\n",
                &[],
            ),
            ("def f() -> int: pass\n", &[]),
        ],
    );
}

/// What sits beside a Protocol without being a member of one.
#[test]
fn the_protocol_exemption_reaches_only_its_members() {
    assert_stubs(
        "app/x.py",
        &[
            (
                "class A(ProtocolBase):\n    def f(self): ...\n",
                &[(2, ADVISORY)],
            ),
            (
                "class A(Base[Protocol]):\n    def f(self): ...\n",
                &[(2, ADVISORY)],
            ),
            (
                "class A(metaclass=Protocol):\n    def f(self): ...\n",
                &[(2, ADVISORY)],
            ),
            (
                "class P(Protocol):\n    def f(self):\n        def g(): ...\n        return g\n",
                &[(3, ADVISORY)],
            ),
            (
                "class P(Protocol):\n    class A:\n        def f(self): ...\n",
                &[(3, ADVISORY)],
            ),
            // Raising is a placeholder, not an empty body, and still blocks.
            (
                "class P(Protocol):\n    def f(self):\n        raise NotImplementedError\n",
                &[(3, BLOCKING)],
            ),
        ],
    );
}

#[test]
fn an_empty_python_test_is_assertion_free_and_not_also_a_stub() {
    for body in ["...", "\"\"\"Doc.\"\"\"", "pass"] {
        assert_stubs(
            "tests/test_x.py",
            &[(&format!("def test_f():\n    {body}\n"), &[])],
        );
    }
}

#[test]
fn typescript_functions_bound_to_a_name_are_checked_like_declarations() {
    for path in ["web/x.ts", "web/x.tsx", "web/x.js", "web/x.jsx"] {
        assert_stubs(
            path,
            &[
                ("function f() {}\n", &[(1, ADVISORY)]),
                ("export const f = async (x) => {};\n", &[(1, ADVISORY)]),
                ("const f = function () {};\n", &[(1, ADVISORY)]),
                (
                    "export const f =\n  async (\n    x,\n  ) => {};\n",
                    &[(1, ADVISORY)],
                ),
                ("const f = function* named() {};\n", &[(1, ADVISORY)]),
                ("const a = 1,\n  f = (() => {});\n", &[(2, ADVISORY)]),
                ("const f = () => {\n  // TODO\n};\n", &[(1, BLOCKING)]),
                (
                    "const f = function () { /* not implemented */ };\n",
                    &[(1, BLOCKING)],
                ),
                (
                    "export default async () => {\n  // TODO\n};\n",
                    &[(1, BLOCKING)],
                ),
                ("export default function () {}\n", &[(1, ADVISORY)]),
            ],
        );
    }
    assert_stubs(
        "web/x.ts",
        &[
            ("const f = (() => {}) as F;\n", &[(1, ADVISORY)]),
            ("const f = (() => {}) satisfies F;\n", &[(1, ADVISORY)]),
            ("const f = <F>(() => {});\n", &[(1, ADVISORY)]),
            ("const f = (() => {})!;\n", &[(1, ADVISORY)]),
            ("const f: F = () => {};\n", &[(1, ADVISORY)]),
        ],
    );
}

#[test]
fn typescript_inline_no_ops_and_expression_bodies_are_clean() {
    for path in ["web/x.ts", "web/x.tsx", "web/x.js", "web/x.jsx"] {
        assert_stubs(
            path,
            &[
                ("p.catch(() => {});\n", &[]),
                ("const p = q.catch(() => {});\n", &[]),
                ("const c = createContext(() => {});\n", &[]),
                ("const c = memo(function () {});\n", &[]),
                ("const f = props.f || (() => {});\n", &[]),
                ("const f = ready ? run : () => {};\n", &[]),
                ("const { f = () => {} } = props;\n", &[]),
                ("const o = { onError: () => {} };\n", &[]),
                ("function g(cb = () => {}) { cb(); }\n", &[]),
                ("const g = ({ cb = () => {} }) => cb();\n", &[]),
                ("const f = x => x;\n", &[]),
                ("const f = () => [];\n", &[]),
                ("const f = () => ({});\n", &[]),
                ("const f = () => \"\";\n", &[]),
                ("const f = () => () => {};\n", &[]),
                ("class A { constructor() {} }\n", &[]),
            ],
        );
    }
    for path in ["web/x.tsx", "web/x.jsx"] {
        assert_stubs(path, &[("const b = <A onClick={() => {}} />;\n", &[])]);
    }
}

/// A `let`, a `var` and a class field can be assigned again, and an empty
/// function in one is mostly the value it holds until it is: a promise's
/// `resolve` before the executor runs, a handler before one is registered.
#[test]
fn a_no_op_held_by_something_assignable_is_a_default() {
    for path in ["web/x.ts", "web/x.tsx", "web/x.js", "web/x.jsx"] {
        assert_stubs(
            path,
            &[
                ("let resolve = () => {};\n", &[]),
                (
                    "let release = () => { /* placeholder: assigned below */ };\nawait new Promise((r) => { release = r; });\n",
                    &[],
                ),
                ("export let f = function () {};\n", &[]),
                ("var f = function () {};\n", &[]),
                (
                    "class C {\n  onChange = () => {};\n  static #p = () => { /* for now */ };\n}\n",
                    &[],
                ),
            ],
        );
    }
    assert_stubs(
        "web/x.ts",
        &[
            ("let resolve: () => void = () => {};\n", &[]),
            (
                "class C implements CVA {\n  onChange: (v: string) => void = () => {};\n  private onTouched = () => {};\n  @Input()\n  save: F = () => {};\n}\n",
                &[],
            ),
        ],
    );
}

/// The finding belongs to the line that names the function, so a marker above
/// it and an unchanged declaration mean what they do for `function f() {}`.
#[test]
fn a_bound_function_answers_to_its_own_declaration_line() {
    let allowed = "diff --git a/web/x.ts b/web/x.ts
new file mode 100644
--- /dev/null
+++ b/web/x.ts
@@ -0,0 +1,4 @@
+// allow-stub: the endpoint ships in TASK-31
+export const save = async () => {
+  // TODO
+};
";
    let findings = detect_stubs_with(&parse_unified(allowed).unwrap(), &|_| None);
    let blocking = findings.iter().filter(|f| f.severity == BLOCKING).count();
    assert_eq!(blocking, 0, "{findings:?}");
    assert!(
        findings
            .iter()
            .any(|f| f.gate == GATE_STUB_ALLOWED && f.line == 2 && f.message.contains("(was: ")),
        "the marker covered no finding on the declaration: {findings:?}"
    );

    let untouched = "diff --git a/web/x.ts b/web/x.ts
--- a/web/x.ts
+++ b/web/x.ts
@@ -1,2 +1,3 @@
 export const save = async () => {
+  // about to change
 };
";
    let post = "export const save = async () => {\n  // about to change\n};\n";
    let findings = detect_stubs_with(&parse_unified(untouched).unwrap(), &|_| {
        Some(post.to_string())
    });
    assert!(findings.is_empty(), "{findings:?}");
}

#[test]
fn go_empty_bodies_are_reported_and_declarations_are_not() {
    assert_stubs(
        "pkg/x.go",
        &[
            ("package p\n\nfunc F() {}\n", &[(3, ADVISORY)]),
            ("package p\n\nfunc (s *S) F() {\n}\n", &[(3, ADVISORY)]),
            ("package p\n\nfunc F() {\n\t// TODO\n}\n", &[(3, BLOCKING)]),
            (
                "package p\n\nfunc F() { /* not implemented */ }\n",
                &[(3, BLOCKING)],
            ),
            ("package p\n\nfunc F() int\n", &[]),
            ("package p\n\ntype I interface{ F() }\n", &[]),
            ("package p\n\nfunc F() { g(func() {}) }\n", &[]),
            ("package p\n\nfunc F() { return }\n", &[]),
        ],
    );
}

/// A comment between a signature and its block is about the signature (a bound
/// to relax, a name to change), so only one inside the block marks the body.
#[test]
fn a_comment_between_the_signature_and_the_block_is_not_in_the_body() {
    assert_stubs(
        "src/x.rs",
        &[
            ("fn f() /* TODO */ {}\n", &[(1, ADVISORY)]),
            (
                "fn f<T>(_t: T)\nwhere\n    T: Clone, // TODO: relax this bound\n{\n}\n",
                &[(1, ADVISORY)],
            ),
            ("fn f(_e: E) // TODO: rename\n{\n}\n", &[(1, ADVISORY)]),
            ("fn f() {\n    // TODO\n}\n", &[(1, BLOCKING)]),
        ],
    );
    assert_stubs(
        "pkg/x.go",
        &[(
            "package p\n\nfunc F() /* TODO: return an error */ {\n}\n",
            &[(3, ADVISORY)],
        )],
    );
    assert_stubs(
        "src/X.java",
        &[
            (
                "class X {\n  void f() throws E // TODO: narrow the exception\n  { }\n}\n",
                &[(2, ADVISORY)],
            ),
            (
                "class X {\n  void f() {\n    // TODO\n  }\n}\n",
                &[(2, BLOCKING)],
            ),
        ],
    );
    assert_stubs(
        "src/X.cs",
        &[
            (
                "class X {\n    void F<T>() where T : new() // TODO: relax constraint\n    { }\n}\n",
                &[(2, ADVISORY)],
            ),
            (
                "class X {\n    [Attr] // TODO: rename\n    void F() {}\n}\n",
                &[(3, ADVISORY)],
            ),
            (
                "class X {\n    void F()\n    {\n        // TODO\n    }\n}\n",
                &[(2, BLOCKING)],
            ),
        ],
    );
    assert_stubs(
        "web/x.ts",
        &[
            (
                "function g(): void /* TODO: narrow type */ {}\n",
                &[(1, ADVISORY)],
            ),
            (
                "const g = (): void /* TODO: narrow type */ => {};\n",
                &[(1, ADVISORY)],
            ),
        ],
    );
}
