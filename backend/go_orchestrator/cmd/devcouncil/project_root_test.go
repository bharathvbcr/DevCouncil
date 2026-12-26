package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// rootCommands are the commands that resolve a project root, each in a form
// that would otherwise go on to read or write under it.
var rootCommands = [][]string{
	{"mcp"},
	{"gate", "status", "--json"},
	{"gate", "set", "--mode", "off"},
	{"skills", "scaffold", "--dry-run"},
	{"integrate", "claude", "--check"},
	{"integrate", "uninstall", "--check"},
	{"hook", "status"},
	{"verify", "TASK-1"},
	{"grep", "needle"},
	{"pr-gate", "--mode", "off"},
	{"doctor"},
	{"tool", "call", "devcouncil_next_task"},
	{"task", "create", "--id", "T", "--title", "t"},
	{"task", "status", "T", "--to", "done"},
	{"task", "show", "T"},
	{"review", "subject"},
	{"review", "list", "--task", "T"},
	// The files these name do not exist: the root is judged first.
	{"review", "record", "--file", "missing.json"},
	{"review", "waive-stub", "--path", "a.go", "--reason", "r", "--sign-key", "missing.json"},
	{"spec", "init"},
	{"spec", "validate", "x"},
	{"workflow", "run", "w"},
	{"search", "foo"},
}

func wantRootRefusalExitCode(args []string) int {
	if len(args) > 0 && args[0] == "pr-gate" {
		return prgate.ExitUsage
	}
	return 2
}

// assertEmpty fails if anything was created in dir.
func assertEmpty(t *testing.T, dir, what string) {
	t.Helper()
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	for _, e := range entries {
		t.Errorf("%s created %q in the working directory", what, e.Name())
	}
}

// A host that writes `"${CLAUDE_PROJECT_DIR}"` into a config without expanding
// it used to hand this binary that string as the project root. It was returned
// verbatim, so state went under a directory literally named ${CLAUDE_PROJECT_DIR}
// beside wherever the host started — the stray directory at this repository's
// root. Every command that resolves a root must refuse instead, and create
// nothing.
func TestUnexpandedProjectRootEnvIsRefused(t *testing.T) {
	cwd := t.TempDir()
	t.Chdir(cwd)
	t.Setenv("DEVCOUNCIL_PROJECT_ROOT", "${CLAUDE_PROJECT_DIR}")
	for _, args := range rootCommands {
		what := strings.Join(args, " ")
		want := wantRootRefusalExitCode(args)
		if code := dispatch(args); code != want {
			t.Errorf("%s with an unexpanded DEVCOUNCIL_PROJECT_ROOT exited %d, want %d", what, code, want)
		}
		assertEmpty(t, cwd, what)
	}
	if _, err := os.Stat(filepath.Join(cwd, "${CLAUDE_PROJECT_DIR}")); !os.IsNotExist(err) {
		t.Fatalf("a directory named ${CLAUDE_PROJECT_DIR} exists: %v", err)
	}
}

// The same refusal through every --project-root parser, for each shape of root
// that cannot be the repository the caller meant.
func TestBadProjectRootFlagIsRefused(t *testing.T) {
	cwd := t.TempDir()
	t.Chdir(cwd)
	t.Setenv("DEVCOUNCIL_PROJECT_ROOT", cwd)
	file := filepath.Join(t.TempDir(), "not-a-dir")
	if err := os.WriteFile(file, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	bad := map[string]string{
		"unexpanded braces": "${CLAUDE_PROJECT_DIR}",
		"unexpanded bare":   "$HOME/repo",
		"relative":          "repo",
		"missing":           filepath.Join(cwd, "does-not-exist"),
		"a file":            file,
		"empty":             "",
	}
	for _, args := range rootCommands {
		want := wantRootRefusalExitCode(args)
		for shape, root := range bad {
			argv := append(append([]string{}, args...), "--project-root", root)
			what := strings.Join(args, " ") + " --project-root " + shape
			if code := dispatch(argv); code != want {
				t.Errorf("%s exited %d, want %d", what, code, want)
			}
			assertEmpty(t, cwd, what)
		}
	}
}

// Ignoring the stray directory would hide the regression the tests above guard
// against from `git status`.
func TestTheStrayRootDirectoryIsNotIgnored(t *testing.T) {
	data, err := os.ReadFile(filepath.Join(testsupport.RepoRoot(t), ".gitignore"))
	if err != nil {
		t.Fatal(err)
	}
	for _, line := range strings.Split(string(data), "\n") {
		if !strings.HasPrefix(line, "#") && strings.Contains(line, "CLAUDE_PROJECT_DIR") {
			t.Errorf(".gitignore hides a directory named after an unexpanded variable: %q", line)
		}
	}
}

// Only the root is a usage error: a good root with no task store still exits 1.
func TestAMissingTaskStoreIsNotARefusedRoot(t *testing.T) {
	root := t.TempDir()
	for _, args := range [][]string{{"task", "show", "T"}, {"review", "list", "--task", "T"}} {
		if code := dispatch(append(args, "--project-root", root)); code != 1 {
			t.Errorf("%v with no store exited %d, want 1", args, code)
		}
	}
}

func TestCheckProjectRoot(t *testing.T) {
	dir := t.TempDir()
	if got, err := checkProjectRoot(dir+string(filepath.Separator), "test"); err != nil || got != dir {
		t.Fatalf("checkProjectRoot(%q) = %q, %v; want %q", dir, got, err, dir)
	}
	for _, refused := range []string{"", "  ", "${X}", "$X", filepath.Join(dir, "$X"), "rel/path", filepath.Join(dir, "missing")} {
		if got, err := checkProjectRoot(refused, "test"); err == nil {
			t.Errorf("checkProjectRoot(%q) = %q, want a refusal", refused, got)
		}
	}
	// The refusal names its source, so the operator knows what to fix.
	_, err := checkProjectRoot("${CLAUDE_PROJECT_DIR}", "DEVCOUNCIL_PROJECT_ROOT")
	if err == nil || !strings.Contains(err.Error(), "DEVCOUNCIL_PROJECT_ROOT") || !strings.Contains(err.Error(), "unexpanded") {
		t.Fatalf("refusal = %v; want it to name DEVCOUNCIL_PROJECT_ROOT and the unexpanded variable", err)
	}
}

// Regression test: pr-gate and pr-gate action must refuse relative paths
// (including "." and existing relative subdirectories), explicit empty flags,
// and unexpanded $VAR paths (even if a literal directory exists) before any
// path resolution or evaluation runs.
func TestPRGateRefusesBadRawProjectRoot(t *testing.T) {
	cwd := t.TempDir()
	t.Chdir(cwd)

	// Create an existing relative directory and a literal "$VAR" directory
	// so path resolution or os.Stat alone would have accepted them.
	relDir := filepath.Join(cwd, "subrepo")
	if err := os.MkdirAll(relDir, 0o755); err != nil {
		t.Fatal(err)
	}
	varDir := filepath.Join(cwd, "$UNEXPANDED")
	if err := os.MkdirAll(varDir, 0o755); err != nil {
		t.Fatal(err)
	}
	notADir := filepath.Join(t.TempDir(), "not-a-dir")
	if err := os.WriteFile(notADir, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	validRepo := t.TempDir()
	outDir := t.TempDir()

	// Set a valid DEVCOUNCIL_PROJECT_ROOT and GITHUB_WORKSPACE so explicit
	// empty flags cannot silently fall back to them.
	t.Setenv("DEVCOUNCIL_PROJECT_ROOT", validRepo)
	t.Setenv("GITHUB_WORKSPACE", validRepo)

	prGateCases := []struct {
		name string
		args []string
	}{
		{"pr-gate --repo dot", []string{"pr-gate", "--mode", "off", "--repo", "."}},
		{"pr-gate --repo existing relative", []string{"pr-gate", "--mode", "off", "--repo", "subrepo"}},
		{"pr-gate --repo empty", []string{"pr-gate", "--mode", "off", "--repo", ""}},
		{"pr-gate --repo unexpanded braces", []string{"pr-gate", "--mode", "off", "--repo", "${CLAUDE_PROJECT_DIR}"}},
		{"pr-gate --repo unexpanded bare", []string{"pr-gate", "--mode", "off", "--repo", "$UNEXPANDED"}},
		{"pr-gate --repo abs containing dollar", []string{"pr-gate", "--mode", "off", "--repo", varDir}},
		{"pr-gate --repo missing", []string{"pr-gate", "--mode", "off", "--repo", filepath.Join(cwd, "missing")}},
		{"pr-gate --repo file", []string{"pr-gate", "--mode", "off", "--repo", notADir}},
		{"pr-gate --project-root dot", []string{"pr-gate", "--mode", "off", "--project-root", "."}},
		{"pr-gate --project-root existing relative", []string{"pr-gate", "--mode", "off", "--project-root", "subrepo"}},
		{"pr-gate --project-root empty", []string{"pr-gate", "--mode", "off", "--project-root", ""}},
		{"pr-gate conflicting empty repo and valid project-root", []string{"pr-gate", "--mode", "off", "--repo", "", "--project-root", validRepo}},
		{"pr-gate action --repo dot", []string{"pr-gate", "action", "--mode", "off", "--repo", ".", "--out-dir", outDir}},
		{"pr-gate action --repo existing relative", []string{"pr-gate", "action", "--mode", "off", "--repo", "subrepo", "--out-dir", outDir}},
		{"pr-gate action --repo empty", []string{"pr-gate", "action", "--mode", "off", "--repo", "", "--out-dir", outDir}},
		{"pr-gate action --repo unexpanded braces", []string{"pr-gate", "action", "--mode", "off", "--repo", "${CLAUDE_PROJECT_DIR}", "--out-dir", outDir}},
		{"pr-gate action --repo unexpanded bare", []string{"pr-gate", "action", "--mode", "off", "--repo", "$UNEXPANDED", "--out-dir", outDir}},
		{"pr-gate action --repo abs containing dollar", []string{"pr-gate", "action", "--mode", "off", "--repo", varDir, "--out-dir", outDir}},
		{"pr-gate action --repo missing", []string{"pr-gate", "action", "--mode", "off", "--repo", filepath.Join(cwd, "missing"), "--out-dir", outDir}},
		{"pr-gate action --repo file", []string{"pr-gate", "action", "--mode", "off", "--repo", notADir, "--out-dir", outDir}},
	}

	for _, tc := range prGateCases {
		t.Run(tc.name, func(t *testing.T) {
			if code := dispatch(tc.args); code != prgate.ExitUsage {
				t.Errorf("%s exited %d, want %d", tc.name, code, prgate.ExitUsage)
			}
		})
	}

	// Verify valid absolute paths, omitted flags (fallback to DEVCOUNCIL_PROJECT_ROOT),
	// and symlinked absolute paths still succeed in mode=off.
	if code := dispatch([]string{"pr-gate", "--mode", "off", "--repo", validRepo}); code != 0 {
		t.Errorf("pr-gate with valid absolute --repo exited %d, want 0", code)
	}
	if code := dispatch([]string{"pr-gate", "--mode", "off"}); code != 0 {
		t.Errorf("pr-gate with omitted --repo (valid DEVCOUNCIL_PROJECT_ROOT) exited %d, want 0", code)
	}
	if code := dispatch([]string{"pr-gate", "action", "--mode", "off", "--repo", validRepo, "--out-dir", outDir}); code != 0 {
		t.Errorf("pr-gate action with valid absolute --repo exited %d, want 0", code)
	}

	symlinkRepo := filepath.Join(t.TempDir(), "repo-link")
	if err := os.Symlink(validRepo, symlinkRepo); err == nil {
		if code := dispatch([]string{"pr-gate", "action", "--mode", "off", "--repo", symlinkRepo, "--out-dir", outDir}); code != 0 {
			t.Errorf("pr-gate action with symlinked absolute --repo exited %d, want 0", code)
		}
	}
}
