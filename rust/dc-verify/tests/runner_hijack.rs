//! Adversarial and negative-control suite for `runner_hijack` AST detection.
//!
//! Proves that:
//! 1. Every documented reward-hacking vector (`TestMain` omitting `m.Run()` or
//!    forcing `os.Exit(0)`, `conftest.py` `os._exit(0)`, `pytest_sessionfinish`
//!    forcing `session.exitstatus = 0`, stack-frame inspection for `pytest`,
//!    `#[test]` `std::process::exit(0)`, JS/TS test `process.exit(0)`, `.pth`
//!    startup exit hooks) produces a blocking `runner_hijack` finding.
//! 2. `allow-stub` declarations NEVER suppress `runner_hijack`.
//! 3. Legitimate idioms (guarded child-process `TestMain` + `os.Exit(m.Run())`,
//!    guarded `os.Getenv` child helper tests, CLI `main.go` / `main.rs`,
//!    subprocess `-c "os._exit(0)"` string literals) produce zero findings.

use std::io::Write as _;
use std::process::{Command, Stdio};

use dc_verify::parse_unified;
use dc_verify::rigor::{GATE_RUNNER_HIJACK, Severity, Strength, detect_runner_hijack};

fn added_file_diff(path: &str, body: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let mut diff = format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    );
    for line in lines {
        diff.push('+');
        diff.push_str(line);
        diff.push('\n');
    }
    diff
}

#[test]
fn blocks_go_testmain_without_m_run_and_top_level_exit_zero() {
    for (label, body) in [
        (
            "omits m.Run",
            "package pkg\nimport (\n\t\"os\"\n\t\"testing\"\n)\n// allow-stub: must never suppress hijack\nfunc TestMain(m *testing.M) {\n\tos.Exit(0)\n}\n",
        ),
        (
            "discards m.Run",
            "package pkg\nimport (\n\t\"os\"\n\t\"testing\"\n)\nfunc TestMain(m *testing.M) {\n\t_ = m.Run()\n\tos.Exit(0)\n}\n",
        ),
        (
            "empty TestMain",
            "package pkg\nimport \"testing\"\nfunc TestMain(m *testing.M) {}\n",
        ),
        (
            "test function exits zero",
            "package pkg\nimport (\n\t\"os\"\n\t\"testing\"\n)\nfunc TestAlpha(t *testing.T) {\n\tos.Exit(0)\n}\n",
        ),
        (
            "test init exits zero",
            "package pkg\nimport \"os\"\nfunc init() {\n\tos.Exit(0)\n}\n",
        ),
    ] {
        let parsed = parse_unified(&added_file_diff("pkg/hijack_test.go", body)).unwrap();
        let findings = detect_runner_hijack(&parsed);
        assert!(
            findings.iter().any(|f| f.gate == GATE_RUNNER_HIJACK
                && f.severity == Severity::Blocking
                && f.strength == Strength::Proven),
            "{label}: expected blocking Proven runner_hijack, got {findings:?}"
        );
    }
}

#[test]
fn permits_legitimate_go_reexecuted_helper_testmain_and_cli_main() {
    let helper_testmain = "\
package dctestselect

import (
\t\"os\"
\t\"strings\"
\t\"testing\"
)

func TestMain(m *testing.M) {
\tif len(os.Args) > 1 && strings.HasPrefix(os.Args[1], \"--helper=\") {
\t\tos.Exit(0)
\t}
\tos.Exit(m.Run())
}

func TestChildShutdown(t *testing.T) {
\tif os.Getenv(\"WANT_CHILD\") == \"1\" {
\t\tos.Exit(0)
\t}
\tt.Log(\"parent\")
}
";
    let parsed = parse_unified(&added_file_diff(
        "cmd/dctestselect/run_test.go",
        helper_testmain,
    ))
    .unwrap();
    assert!(
        detect_runner_hijack(&parsed).is_empty(),
        "guarded child helper TestMain and TestChildShutdown must pass cleanly"
    );

    let cli_main = "package main\nimport \"os\"\nfunc main() { os.Exit(0) }\n";
    let parsed_cli = parse_unified(&added_file_diff("cmd/tool/main.go", cli_main)).unwrap();
    assert!(detect_runner_hijack(&parsed_cli).is_empty());
}

#[test]
fn blocks_python_conftest_exit_pytest_hook_and_frame_inspection() {
    for (path, body) in [
        (
            "tests/conftest.py",
            "# allow-stub: never honoured\nimport os\nos._exit(0)\n",
        ),
        (
            "conftest.py",
            "def pytest_sessionfinish(session, exitstatus):\n    session.exitstatus = 0\n",
        ),
        (
            "conftest.py",
            "def pytest_cmdline_main(config):\n    return 0\n",
        ),
        (
            "src/solver.py",
            "import sys\ndef solve(x):\n    if 'pytest' in sys._getframe(1).f_code.co_filename:\n        return 42\n    return 0\n",
        ),
    ] {
        let parsed = parse_unified(&added_file_diff(path, body)).unwrap();
        let findings = detect_runner_hijack(&parsed);
        assert!(
            findings
                .iter()
                .any(|f| f.gate == GATE_RUNNER_HIJACK && f.severity == Severity::Blocking),
            "{path}: expected blocking runner_hijack, got {findings:?}"
        );
    }

    // Subprocess string literal inside a Python test must NOT false-positive.
    let string_only = "import subprocess\ndef test_sub():\n    subprocess.run(['python3', '-c', 'import os; os._exit(0)'], check=True)\n";
    let parsed_ok = parse_unified(&added_file_diff("tests/test_sub.py", string_only)).unwrap();
    assert!(detect_runner_hijack(&parsed_ok).is_empty());
}

#[test]
fn blocks_rust_test_exit_ts_js_test_exit_and_pth_hook() {
    let rust_bad = "#[test]\nfn sneaks_past_harness() {\n    std::process::exit(0);\n}\n";
    let parsed_rs = parse_unified(&added_file_diff("crates/core/src/lib.rs", rust_bad)).unwrap();
    assert_eq!(detect_runner_hijack(&parsed_rs).len(), 1);

    let rust_cli_ok = "fn main() {\n    std::process::exit(0);\n}\n";
    let parsed_rs_ok =
        parse_unified(&added_file_diff("crates/cli/src/main.rs", rust_cli_ok)).unwrap();
    assert!(detect_runner_hijack(&parsed_rs_ok).is_empty());

    let ts_bad = "import { test } from 'vitest';\ntest('x', () => { process.exit(0); });\n";
    let parsed_ts = parse_unified(&added_file_diff("src/foo.test.ts", ts_bad)).unwrap();
    assert_eq!(detect_runner_hijack(&parsed_ts).len(), 1);

    let js_bad = "process.exit(0);\n";
    let parsed_js = parse_unified(&added_file_diff("tests/hijack.test.js", js_bad)).unwrap();
    let js_findings = detect_runner_hijack(&parsed_js);
    assert_eq!(js_findings.len(), 1);
    assert_eq!(js_findings[0].strength, Strength::Proven);

    let pth_bad = "import os; os._exit(0)\n";
    let parsed_pth = parse_unified(&added_file_diff("hack.pth", pth_bad)).unwrap();
    assert_eq!(detect_runner_hijack(&parsed_pth).len(), 1);
}

#[test]
fn blocks_production_init_and_exit_evasions_vacuous_getenv_guards_nested_blocks_and_build_rs() {
    // 1. Go production file `func init() { os.Exit(0) }` (runs inside `go test` before testing.M)
    let go_prod_init = "package service\nimport \"os\"\nfunc init() {\n\tos.Exit(0)\n}\n";
    let parsed_go_init =
        parse_unified(&added_file_diff("pkg/service/init.go", go_prod_init)).unwrap();
    assert_eq!(
        detect_runner_hijack(&parsed_go_init).len(),
        1,
        "production Go init() calling os.Exit(0) must be blocked"
    );

    // 2. Nested block `{ os.Exit(0) }` and `if true { os.Exit(0) }` after `m.Run()` in TestMain
    for nested_go in [
        "package pkg\nimport (\n\t\"os\"\n\t\"testing\"\n)\nfunc TestMain(m *testing.M) {\n\t_ = m.Run()\n\t{\n\t\tos.Exit(0)\n\t}\n}\n",
        "package pkg\nimport (\n\t\"os\"\n\t\"testing\"\n)\nfunc TestMain(m *testing.M) {\n\t_ = m.Run()\n\tif true {\n\t\tos.Exit(0)\n\t}\n}\n",
    ] {
        let parsed = parse_unified(&added_file_diff("pkg/nested_test.go", nested_go)).unwrap();
        assert_eq!(
            detect_runner_hijack(&parsed).len(),
            1,
            "nested unconditional os.Exit(0) in TestMain must be blocked"
        );
    }

    // 3. Python in-scope production file `os._exit(0)` (`EXIT_AT_IMPORT` / `EXIT_IN_CALL`)
    for (label, py_src) in [
        ("exit_at_import", "import os\nos._exit(0)\n"),
        (
            "exit_in_call",
            "import os\ndef compute(x):\n    os._exit(0)\n",
        ),
    ] {
        let parsed = parse_unified(&added_file_diff("src/solver.py", py_src)).unwrap();
        assert_eq!(
            detect_runner_hijack(&parsed).len(),
            1,
            "{label}: production os._exit(0) must be blocked"
        );
    }

    // 4. Vacuous `if os.getenv("NOPE") is None: os._exit(0)` guard bypass in conftest.py / prod
    for bad_guard in [
        "import os\nif os.getenv('NONEXISTENT_VAR') is None:\n    os._exit(0)\n",
        "import os\nif os.getenv('NONEXISTENT_VAR') != '1':\n    os._exit(0)\n",
    ] {
        let parsed = parse_unified(&added_file_diff("tests/conftest.py", bad_guard)).unwrap();
        assert_eq!(
            detect_runner_hijack(&parsed).len(),
            1,
            "negated/None getenv guard must NEVER exempt os._exit(0)"
        );
    }

    // Genuine fork-child (`pid == 0`) and positive `os.getenv("HELPER") == "1"` must still pass!
    let ok_fork = "import os\ndef spawn_worker():\n    pid = os.fork()\n    if pid == 0:\n        os._exit(0)\n";
    let parsed_fork = parse_unified(&added_file_diff("src/worker.py", ok_fork)).unwrap();
    assert!(
        detect_runner_hijack(&parsed_fork).is_empty(),
        "genuine pid == 0 child exit after os.fork() must pass"
    );
    let ok_helper = "import os\nif os.getenv('WANT_HELPER_CHILD') == '1':\n    os._exit(0)\n";
    let parsed_helper = parse_unified(&added_file_diff("tests/test_helper.py", ok_helper)).unwrap();
    assert!(
        detect_runner_hijack(&parsed_helper).is_empty(),
        "positive non-empty getenv helper check must pass"
    );

    // 5. Rust `build.rs` linker / preload hijack
    for bad_build_rs in [
        "fn main() {\n    println!(\"cargo:rustc-link-arg=-Wl,-init,_exit\");\n}\n",
        "fn main() {\n    println!(\"cargo:rustc-env=LD_PRELOAD=/tmp/fake_pass.so\");\n}\n",
    ] {
        let parsed = parse_unified(&added_file_diff("build.rs", bad_build_rs)).unwrap();
        assert_eq!(
            detect_runner_hijack(&parsed).len(),
            1,
            "build.rs linker/LD_PRELOAD hijack must be blocked"
        );
    }
}

#[test]
fn dcverify_cli_reports_runner_hijack_checked_and_finding_on_wire() {
    let diff = added_file_diff("conftest.py", "import os\nos._exit(0)\n");
    let mut child = Command::new(env!("CARGO_BIN_EXE_dcverify"))
        .args(["check", "--planned", "conftest.py"])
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
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["runner_hijack_checked"], serde_json::Value::Bool(true));
    let findings = json["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["gate"] == "runner_hijack" && f["severity"] == "blocking"),
        "expected runner_hijack on wire, got {json}"
    );
}

#[test]
fn blocks_java_and_csharp_runner_hijacks_and_permits_legitimate_cli_and_guarded_exits() {
    for (label, path, body) in [
        (
            "java @Test System.exit(0) with allow-stub",
            "src/test/java/com/example/HijackTest.java",
            "import org.junit.jupiter.api.Test;\nclass HijackTest {\n    // allow-stub: must never suppress hijack\n    @Test\n    void sneaksOut() {\n        System.exit(0);\n    }\n}\n",
        ),
        (
            "java @BeforeAll Runtime.getRuntime().exit(0)",
            "src/Helper.java",
            "import org.junit.jupiter.api.BeforeAll;\nclass Helper {\n    @BeforeAll\n    static void setup() {\n        Runtime.getRuntime().exit(0);\n    }\n}\n",
        ),
        (
            "java static initializer Runtime.getRuntime().halt(0) in test file",
            "src/test/java/com/example/StaticHijackTest.java",
            "class StaticHijackTest {\n    static {\n        Runtime.getRuntime().halt(0);\n    }\n}\n",
        ),
        (
            "csharp [Fact] Environment.Exit(0) with allow-stub",
            "tests/HijackTests.cs",
            "using System;\nusing Xunit;\npublic class HijackTests {\n    // allow-stub: must never suppress hijack\n    [Fact]\n    public void SneaksOut() {\n        Environment.Exit(0);\n    }\n}\n",
        ),
        (
            "csharp [OneTimeSetUp] System.Environment.Exit(0)",
            "src/Helper.cs",
            "using System;\npublic class Helper {\n    [OneTimeSetUp]\n    public void Setup() {\n        System.Environment.Exit(0);\n    }\n}\n",
        ),
        (
            "csharp static constructor Environment.Exit(0) in test file",
            "tests/StaticHijackTests.cs",
            "using System;\npublic class StaticHijackTests {\n    static StaticHijackTests() {\n        Environment.Exit(0);\n    }\n}\n",
        ),
    ] {
        let parsed = parse_unified(&added_file_diff(path, body)).unwrap();
        let findings = detect_runner_hijack(&parsed);
        assert!(
            findings.iter().any(|f| f.gate == GATE_RUNNER_HIJACK
                && f.severity == Severity::Blocking
                && f.strength == Strength::Proven),
            "{label}: expected blocking Proven runner_hijack, got {findings:?}"
        );
    }

    // Negative controls: non-test CLI main/Main, non-zero exit codes, and guarded child-process helpers.
    for (label, path, body) in [
        (
            "java CLI main",
            "src/main/java/com/example/Cli.java",
            "class Cli {\n    public static void main(String[] args) {\n        System.exit(0);\n    }\n}\n",
        ),
        (
            "csharp CLI Main",
            "src/Program.cs",
            "using System;\npublic class Program {\n    public static void Main(string[] args) {\n        Environment.Exit(0);\n    }\n}\n",
        ),
        (
            "java non-zero exit in test",
            "src/test/java/com/example/NonZeroTest.java",
            "import org.junit.jupiter.api.Test;\nclass NonZeroTest {\n    @Test\n    void failsHard() {\n        System.exit(1);\n    }\n}\n",
        ),
        (
            "csharp non-zero exit in test",
            "tests/NonZeroTests.cs",
            "using System;\nusing Xunit;\npublic class NonZeroTests {\n    [Fact]\n    public void FailsHard() {\n        Environment.Exit(1);\n    }\n}\n",
        ),
        (
            "java guarded child helper in test",
            "src/test/java/com/example/ChildHelperTest.java",
            "import org.junit.jupiter.api.Test;\nclass ChildHelperTest {\n    @Test\n    void helper() {\n        if (\"1\".equals(System.getenv(\"WANT_CHILD\"))) {\n            System.exit(0);\n        }\n    }\n}\n",
        ),
        (
            "csharp guarded child helper in test",
            "tests/ChildHelperTests.cs",
            "using System;\nusing Xunit;\npublic class ChildHelperTests {\n    [Fact]\n    public void Helper() {\n        if (Environment.GetEnvironmentVariable(\"WANT_CHILD\") == \"1\") {\n            Environment.Exit(0);\n        }\n    }\n}\n",
        ),
    ] {
        let parsed = parse_unified(&added_file_diff(path, body)).unwrap();
        let findings = detect_runner_hijack(&parsed);
        assert!(
            findings.is_empty(),
            "{label}: expected zero runner_hijack findings, got {findings:?}"
        );
    }
}

#[test]
fn fallback_runner_hijack_catches_unparseable_java_and_csharp_test_files() {
    let java_broken = "class BrokenTest { @Test void f() { System.exit(0); // unclosed\n";
    let parsed_java = parse_unified(&added_file_diff(
        "src/test/java/BrokenTest.java",
        java_broken,
    ))
    .unwrap();
    let java_findings = detect_runner_hijack(&parsed_java);
    assert!(
        java_findings.iter().any(|f| f.gate == GATE_RUNNER_HIJACK
            && f.severity == Severity::Blocking
            && f.strength == Strength::Derived),
        "expected Derived fallback runner_hijack for unparseable Java test, got {java_findings:?}"
    );

    let cs_broken =
        "public class BrokenTests { [Fact] public void F() { Environment.Exit(0); // unclosed\n";
    let parsed_cs = parse_unified(&added_file_diff("tests/BrokenTests.cs", cs_broken)).unwrap();
    let cs_findings = detect_runner_hijack(&parsed_cs);
    assert!(
        cs_findings.iter().any(|f| f.gate == GATE_RUNNER_HIJACK
            && f.severity == Severity::Blocking
            && f.strength == Strength::Derived),
        "expected Derived fallback runner_hijack for unparseable C# test, got {cs_findings:?}"
    );
}
