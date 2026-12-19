package testplan

import (
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
)

func writeFile(t *testing.T, root, rel, content string) {
	t.Helper()
	abs := filepath.Join(root, filepath.FromSlash(rel))
	if err := os.MkdirAll(filepath.Dir(abs), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(abs, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestPlanTestsAllFiveLanguages(t *testing.T) {
	root := t.TempDir()
	tmpDir := filepath.Join(root, "tmp-scratch")

	// Go module
	writeFile(t, root, "go.mod", "module example.com/app\n\ngo 1.24\n")
	writeFile(t, root, "pkg/a_test.go", "package pkg\n")

	// Rust crate
	writeFile(t, root, "rust/Cargo.toml", "[package]\nname = \"core-crate\" # comment\nversion = \"0.1.0\"\n")
	writeFile(t, root, "rust/tests/it.rs", "#[test] fn ok() {}\n")

	// TypeScript (vitest)
	writeFile(t, root, "web/package.json", `{"devDependencies":{"vitest":"^2.0.0"}}`)
	writeFile(t, root, "web/src/app.test.tsx", "test('ok', () => {})\n")
	writeFile(t, root, "web/src/util.spec.mts", "test('ok', () => {})\n")

	// Python (pyproject.toml)
	writeFile(t, root, "py/pyproject.toml", "[tool.pytest.ini_options]\n")
	writeFile(t, root, "py/tests/test_api.py", "def test_ok(): assert True\n")
	writeFile(t, root, "py/tests/conftest.py", "# fixture\n")

	// Swift (Package.swift)
	writeFile(t, root, "ios/Package.swift", `// swift-tools-version: 5.9
import PackageDescription
let package = Package(
    name: "App",
    targets: [
        .testTarget(name: "AppTests"),
    ]
)
`)
	writeFile(t, root, "ios/Tests/AppTests/AppTests.swift", "import XCTest\n")

	plan := PlanTests(root, []string{
		"pkg/a_test.go",
		"rust/tests/it.rs",
		"web/src/app.test.tsx",
		"web/src/util.spec.mts",
		"py/tests/test_api.py",
		"py/tests/conftest.py",
		"ios/Tests/AppTests/AppTests.swift",
	}, Options{TempDir: tmpDir})

	if len(plan.Unsupported) != 0 {
		t.Fatalf("expected no unsupported paths, got %v", plan.Unsupported)
	}
	if len(plan.Groups) != 5 {
		t.Fatalf("expected 5 runner groups, got %d: %+v", len(plan.Groups), plan.Groups)
	}

	// Verify deterministic ordering: go, rust, typescript, python, swift.
	wantKinds := []string{LangGo, LangRust, LangTypeScript, LangPython, LangSwift}
	for i, wantKind := range wantKinds {
		if plan.Groups[i].Kind != wantKind {
			t.Fatalf("group[%d].Kind = %q, want %q", i, plan.Groups[i].Kind, wantKind)
		}
		// External bare binary invariant for every group.
		if len(plan.Groups[i].Argv) == 0 || strings.ContainsAny(plan.Groups[i].Argv[0], `/\`) {
			t.Errorf("group[%d].Argv[0] = %q must be a bare executable name on PATH", i, plan.Groups[i].Argv[0])
		}
	}

	// Check Go group
	if !reflect.DeepEqual(plan.Groups[0].Argv, []string{"go", "test", "-count=1", "./pkg"}) {
		t.Errorf("go argv = %v", plan.Groups[0].Argv)
	}
	// Check Rust group
	if !reflect.DeepEqual(plan.Groups[1].Argv, []string{"cargo", "test", "--locked", "-p", "core-crate"}) {
		t.Errorf("rust argv = %v", plan.Groups[1].Argv)
	}
	// Check TypeScript group (vitest with --no-install)
	if !reflect.DeepEqual(plan.Groups[2].Argv, []string{"npx", "--no-install", "vitest", "run", "src/app.test.tsx", "src/util.spec.mts"}) {
		t.Errorf("ts argv = %v", plan.Groups[2].Argv)
	}
	if plan.Groups[2].WorkDir != "web" || plan.Groups[2].Runner != RunnerVitest {
		t.Errorf("ts group = %+v", plan.Groups[2])
	}
	// Check Python group (pytest with -p no:cacheprovider and PYTHONDONTWRITEBYTECODE=1)
	if !reflect.DeepEqual(plan.Groups[3].Argv, []string{"pytest", "-p", "no:cacheprovider", "tests", "tests/test_api.py"}) {
		t.Errorf("python argv = %v", plan.Groups[3].Argv)
	}
	if !slices.Contains(plan.Groups[3].Env, "PYTHONDONTWRITEBYTECODE=1") {
		t.Errorf("python env = %v, want PYTHONDONTWRITEBYTECODE=1", plan.Groups[3].Env)
	}
	// Check Swift group (swift test --scratch-path <tmp> --filter AppTests)
	wantScratch := filepath.Join(tmpDir, "dc-swift-scratch")
	if !reflect.DeepEqual(plan.Groups[4].Argv, []string{"swift", "test", "--scratch-path", wantScratch, "--filter", "AppTests"}) {
		t.Errorf("swift argv = %v", plan.Groups[4].Argv)
	}
	if plan.Groups[4].WorkDir != "ios" {
		t.Errorf("swift workdir = %q, want ios", plan.Groups[4].WorkDir)
	}
}

func TestTypeScriptRunnerSelection(t *testing.T) {
	cases := []struct {
		name        string
		packageJSON string
		testFile    string
		wantRunner  string
		wantArgv    []string
		wantUnsup   bool
	}{
		{
			name:        "vitest_from_dev_deps",
			packageJSON: `{"devDependencies":{"vitest":"^1.6.0"}}`,
			testFile:    "src/a.test.ts",
			wantRunner:  RunnerVitest,
			wantArgv:    []string{"npx", "--no-install", "vitest", "run", "src/a.test.ts"},
		},
		{
			name:        "jest_from_dev_deps_with_no_cache",
			packageJSON: `{"devDependencies":{"jest":"^29.0.0"}}`,
			testFile:    "src/a.spec.ts",
			wantRunner:  RunnerJest,
			wantArgv:    []string{"npx", "--no-install", "jest", "--no-cache", "--runTestsByPath", "src/a.spec.ts"},
		},
		{
			name:        "node_test_from_scripts",
			packageJSON: `{"scripts":{"test":"node --test"}}`,
			testFile:    "src/a.test.mts",
			wantRunner:  RunnerNode,
			wantArgv:    []string{"node", "--test", "src/a.test.mts"},
		},
		{
			name:        "scripts_test_precedence_over_deps",
			packageJSON: `{"scripts":{"test":"jest"},"devDependencies":{"vitest":"^2.0.0"}}`,
			testFile:    "src/a.spec.tsx",
			wantRunner:  RunnerJest,
			wantArgv:    []string{"npx", "--no-install", "jest", "--no-cache", "--runTestsByPath", "src/a.spec.tsx"},
		},
		{
			name:        "unrecognized_runner_fails_closed",
			packageJSON: `{"scripts":{"test":"echo no tests"}}`,
			testFile:    "src/a.test.ts",
			wantUnsup:   true,
		},
		{
			name:        "malformed_package_json_fails_closed",
			packageJSON: `{not valid json`,
			testFile:    "src/a.test.ts",
			wantUnsup:   true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			writeFile(t, root, "package.json", tc.packageJSON)
			writeFile(t, root, tc.testFile, "")

			plan := PlanTests(root, []string{tc.testFile}, Options{})
			if tc.wantUnsup {
				if len(plan.Groups) != 0 || !reflect.DeepEqual(plan.Unsupported, []string{tc.testFile}) {
					t.Fatalf("want unsupported [%s], got groups=%+v unsupported=%v", tc.testFile, plan.Groups, plan.Unsupported)
				}
				return
			}
			if len(plan.Unsupported) != 0 || len(plan.Groups) != 1 {
				t.Fatalf("got groups=%+v unsupported=%v", plan.Groups, plan.Unsupported)
			}
			g := plan.Groups[0]
			if g.Runner != tc.wantRunner || !reflect.DeepEqual(g.Argv, tc.wantArgv) {
				t.Fatalf("got runner=%q argv=%v, want runner=%q argv=%v", g.Runner, g.Argv, tc.wantRunner, tc.wantArgv)
			}
		})
	}
}

func TestPythonFallsBackToRepoRootAndSupportsManifests(t *testing.T) {
	t.Run("repo_root_fallback", func(t *testing.T) {
		root := t.TempDir()
		writeFile(t, root, "tests/calc_test.py", "def test_x(): pass\n")
		plan := PlanTests(root, []string{"tests/calc_test.py"}, Options{})
		if len(plan.Unsupported) != 0 || len(plan.Groups) != 1 {
			t.Fatalf("got groups=%+v unsupported=%v", plan.Groups, plan.Unsupported)
		}
		if plan.Groups[0].WorkDir != "." {
			t.Errorf("WorkDir = %q, want .", plan.Groups[0].WorkDir)
		}
		if !reflect.DeepEqual(plan.Groups[0].Argv, []string{"pytest", "-p", "no:cacheprovider", "tests/calc_test.py"}) {
			t.Errorf("Argv = %v", plan.Groups[0].Argv)
		}
	})

	for _, manifest := range []string{"pyproject.toml", "pytest.ini", "setup.cfg"} {
		t.Run(manifest, func(t *testing.T) {
			root := t.TempDir()
			writeFile(t, root, "svc/"+manifest, "[pytest]\n")
			writeFile(t, root, "svc/test_unit.py", "def test_u(): pass\n")
			plan := PlanTests(root, []string{"svc/test_unit.py"}, Options{})
			if len(plan.Unsupported) != 0 || len(plan.Groups) != 1 {
				t.Fatalf("got groups=%+v unsupported=%v", plan.Groups, plan.Unsupported)
			}
			if plan.Groups[0].WorkDir != "svc" {
				t.Errorf("WorkDir = %q, want svc", plan.Groups[0].WorkDir)
			}
			if !reflect.DeepEqual(plan.Groups[0].Argv, []string{"pytest", "-p", "no:cacheprovider", "test_unit.py"}) {
				t.Errorf("Argv = %v", plan.Groups[0].Argv)
			}
		})
	}
}

func TestSwiftCustomTestTargetAndMultipleTargets(t *testing.T) {
	root := t.TempDir()
	writeFile(t, root, "Package.swift", `
// .testTarget(name: "CommentedOut")
/* .testTarget(name: "BlockCommented") */
let package = Package(
    name: "Multi",
    targets: [
        .testTarget(name: "CustomSuite", path: "CustomTests"),
        .testTarget(name: "CoreTests"),
    ]
)
`)
	writeFile(t, root, "CustomTests/ParserTests.swift", "")
	writeFile(t, root, "Tests/CoreTests/ModelTests.swift", "")

	plan := PlanTests(root, []string{
		"CustomTests/ParserTests.swift",
		"Tests/CoreTests/ModelTests.swift",
	}, Options{TempDir: "/tmp/t"})

	if len(plan.Unsupported) != 0 || len(plan.Groups) != 1 {
		t.Fatalf("got groups=%+v unsupported=%v", plan.Groups, plan.Unsupported)
	}
	wantArgv := []string{"swift", "test", "--scratch-path", filepath.Join("/tmp/t", "dc-swift-scratch"), "--filter", "^(CoreTests|CustomSuite)"}
	if !reflect.DeepEqual(plan.Groups[0].Argv, wantArgv) {
		t.Fatalf("argv = %v, want %v", plan.Groups[0].Argv, wantArgv)
	}
}

func TestFailClosedOnMissingManifestOrPathTraversal(t *testing.T) {
	root := t.TempDir()
	plan := PlanTests(root, []string{
		"web/app.spec.ts",            // no package.json
		"ios/Tests/AppTests/A.swift", // no Package.swift
		"../escape/test_evil.py",     // path traversal
		"/abs/path/test_evil.py",     // absolute path
		"README.md",                  // unsupported file
	}, Options{})
	if len(plan.Groups) != 0 {
		t.Fatalf("expected 0 groups, got %+v", plan.Groups)
	}
	if len(plan.Unsupported) != 5 {
		t.Fatalf("expected 5 unsupported paths, got %v", plan.Unsupported)
	}
}

func TestValidateProjectForSourceRequiresPythonManifest(t *testing.T) {
	root := t.TempDir()
	writeFile(t, root, "scripts/helper.py", "def helper():\n    return 1\n")

	if _, reason, ok := ValidateProjectForSource(root, "scripts/helper.py"); ok {
		t.Fatalf("expected helper.py without Python manifest to fail closed, got ok=true")
	} else if !strings.Contains(reason, "pyproject.toml") {
		t.Errorf("reason = %q, want mention of pyproject.toml", reason)
	}

	writeFile(t, root, "py/pyproject.toml", "[tool.pytest.ini_options]\n")
	writeFile(t, root, "py/app.py", "def app():\n    return 1\n")
	if workDir, reason, ok := ValidateProjectForSource(root, "py/app.py"); !ok || workDir != "py" {
		t.Fatalf("expected py/app.py with pyproject.toml to validate with workDir=py, got ok=%t workDir=%q reason=%q", ok, workDir, reason)
	}
}
