package main

import (
	"bytes"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/integrate"
)

// findBuiltDevmap returns the compiled Rust devmap binary for end-to-end tests,
// skipping only if no binary is available.
func findBuiltDevmap(t *testing.T) string {
	t.Helper()
	if p := os.Getenv("DEVMAP_BIN"); p != "" {
		if _, err := os.Stat(p); err == nil {
			return p
		}
	}
	candidates := []string{
		filepath.Join("..", "..", "..", "rust", "target", "debug", "devmap"),
		filepath.Join("..", "..", "..", "rust", "target", "release", "devmap"),
	}
	for _, rel := range candidates {
		abs, err := filepath.Abs(rel)
		if err != nil {
			continue
		}
		if _, err := os.Stat(abs); err == nil {
			return abs
		}
	}
	t.Skip("compiled devmap binary not found (set DEVMAP_BIN or build rust/devmap-cli)")
	return ""
}

func captureCLI(t *testing.T, args ...string) (int, string, string) {
	t.Helper()
	outR, outW, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	errR, errW, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	origOut, origErr := os.Stdout, os.Stderr
	os.Stdout, os.Stderr = outW, errW

	var stdout, stderr bytes.Buffer
	outDone := make(chan struct{})
	errDone := make(chan struct{})
	go func() {
		_, _ = io.Copy(&stdout, outR)
		close(outDone)
	}()
	go func() {
		_, _ = io.Copy(&stderr, errR)
		close(errDone)
	}()

	code := runCLI(args)

	os.Stdout, os.Stderr = origOut, origErr
	_ = outW.Close()
	_ = errW.Close()
	<-outDone
	<-errDone
	_ = outR.Close()
	_ = errR.Close()
	return code, stdout.String(), stderr.String()
}

func writeFakeClaudePlugin(t *testing.T, home string, enabled bool) {
	t.Helper()
	pluginsDir := filepath.Join(home, ".claude", "plugins")
	pluginDir := filepath.Join(pluginsDir, "cache", "devmap-local", "devmap", "0.2.5")
	if err := os.MkdirAll(filepath.Join(pluginDir, "skills"), 0o755); err != nil {
		t.Fatal(err)
	}
	mcpBytes := []byte(`{"mcpServers":{"devmap":{"type":"stdio","command":"devmap","args":["mcp"]}}}`)
	if err := os.WriteFile(filepath.Join(pluginDir, ".mcp.json"), mcpBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	for _, skill := range []string{
		"devmap", "devmap-exploring", "devmap-debugging", "devmap-impact", "devmap-refactoring",
	} {
		dir := filepath.Join(pluginDir, "skills", skill)
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "SKILL.md"), []byte("# "+skill+"\n"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	installed, _ := json.Marshal(map[string]any{
		"version": 2,
		"plugins": map[string]any{
			"devmap@devmap-local": []map[string]any{
				{"scope": "user", "installPath": pluginDir, "version": "0.2.5"},
			},
		},
	})
	if err := os.WriteFile(filepath.Join(pluginsDir, "installed_plugins.json"), installed, 0o644); err != nil {
		t.Fatal(err)
	}
	settings, _ := json.Marshal(map[string]any{
		"enabledPlugins": map[string]bool{
			"devmap@devmap-local": enabled,
		},
	})
	if err := os.WriteFile(filepath.Join(home, ".claude", "settings.json"), settings, 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestMigrateClaudePluginRejectsConflictingFlags(t *testing.T) {
	code, _, stderr := captureCLI(t, "migrate", "claude-plugin", "--dry-run", "--apply")
	if code != 2 {
		t.Fatalf("expected exit 2 for conflicting flags, got %d (stderr=%q)", code, stderr)
	}
	if !strings.Contains(stderr, "conflicting modes") {
		t.Fatalf("expected conflicting modes message, got %q", stderr)
	}
}

func TestMigrateClaudePluginEndToEndWithIntegrateCheckAndDoctor(t *testing.T) {
	devmapBin := findBuiltDevmap(t)
	home := t.TempDir()
	repo := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("CLAUDE_CONFIG_DIR", "")
	t.Setenv("DEVMAP_HOME", "")

	// 1. Configure project-scope Claude integration before adopting the plugin.
	code, _, stderr := captureCLI(t, "integrate", "claude", "--apply", "--project-root", repo, "--devmap-bin", devmapBin)
	if code != 0 {
		t.Fatalf("initial devcouncil integrate claude --apply failed (code=%d): %s", code, stderr)
	}

	// 2. Enable the DevMap Claude plugin.
	writeFakeClaudePlugin(t, home, true)

	// 3. Before migration: `devcouncil integrate claude --check` must exit 1 with needs_attention.
	code, stdout, stderr := captureCLI(t, "integrate", "claude", "--check", "--project-root", repo, "--devmap-bin", devmapBin)
	if code != 1 {
		t.Fatalf("expected integrate claude --check to exit 1 before migration, got %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	var preReceipt integrate.Receipt
	if err := json.Unmarshal([]byte(stdout), &preReceipt); err != nil {
		t.Fatalf("decode pre-migration receipt: %v\nstdout=%s", err, stdout)
	}
	if got := preReceipt.Files[".mcp.json"]; got != "needs_attention" {
		t.Fatalf("expected .mcp.json=needs_attention before migration, got %q (files=%v)", got, preReceipt.Files)
	}
	if got := preReceipt.Files[".claude/skills/devmap-exploring/SKILL.md"]; got != "needs_attention" {
		t.Fatalf("expected skill=needs_attention before migration, got %q", got)
	}

	// 4. Before migration: `devcouncil doctor --json` must surface both duplicate warnings.
	code, stdout, stderr = captureCLI(t, "doctor", "--json", "--project-root", repo, "--devmap-bin", devmapBin)
	if code != 1 {
		t.Fatalf("expected devcouncil doctor to exit 1 before migration, got %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	var preDoctor doctorReport
	if err := json.Unmarshal([]byte(stdout), &preDoctor); err != nil {
		t.Fatalf("decode pre-migration doctor: %v\nstdout=%s", err, stdout)
	}
	if preDoctor.DuplicateMCPRegistrationWarning == "" {
		t.Fatalf("expected duplicate_mcp_registration_warning before migration: %+v", preDoctor)
	}
	if preDoctor.DuplicateClaudeSkillsWarning == "" {
		t.Fatalf("expected duplicate_claude_skills_warning before migration: %+v", preDoctor)
	}

	// 5. Dry-run must preview without modifying disk or creating backups.
	code, stdout, stderr = captureCLI(t, "migrate", "claude-plugin", "--dry-run", "--json", "--project-root", repo, "--devmap-bin", devmapBin)
	if code != 0 {
		t.Fatalf("migrate --dry-run failed (code=%d): %s", code, stderr)
	}
	var dryReport devmap.ClaudePluginMigrationReport
	if err := json.Unmarshal([]byte(stdout), &dryReport); err != nil {
		t.Fatalf("decode dry-run report: %v\nstdout=%s", err, stdout)
	}
	if dryReport.Mode != "dry-run" || len(dryReport.RetiredMCP) < 1 || len(dryReport.RetiredSkills) != 5 {
		t.Fatalf("unexpected dry-run report: %+v", dryReport)
	}
	if _, err := os.Stat(filepath.Join(repo, ".devcouncil", "backups")); !os.IsNotExist(err) {
		t.Fatalf("dry-run must not create .devcouncil/backups")
	}

	// 6. Apply must create backups and retire duplicates cleanly.
	code, stdout, stderr = captureCLI(t, "migrate", "claude-plugin", "--apply", "--json", "--project-root", repo, "--devmap-bin", devmapBin)
	if code != 0 {
		t.Fatalf("migrate --apply failed (code=%d): %s", code, stderr)
	}
	var applyReport devmap.ClaudePluginMigrationReport
	if err := json.Unmarshal([]byte(stdout), &applyReport); err != nil {
		t.Fatalf("decode apply report: %v\nstdout=%s", err, stdout)
	}
	if applyReport.Mode != "apply" || !applyReport.OK || applyReport.BackupDir == nil || !applyReport.ReceiptUpdated {
		t.Fatalf("unexpected apply report: %+v", applyReport)
	}
	if len(applyReport.RetiredMCP) < 1 || len(applyReport.RetiredSkills) != 5 {
		t.Fatalf("expected at least 1 MCP and 5 skills retired: %+v", applyReport)
	}
	if _, err := os.Stat(*applyReport.BackupDir); err != nil {
		t.Fatalf("backup dir missing: %v", err)
	}

	// 7. After migration: `devcouncil integrate claude --check` must exit 0.
	code, stdout, stderr = captureCLI(t, "integrate", "claude", "--check", "--project-root", repo, "--devmap-bin", devmapBin)
	if code != 0 {
		t.Fatalf("expected integrate claude --check to exit 0 after migration, got %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}

	// 8. After migration: `devcouncil doctor --json` must have zero duplicate warnings.
	_, stdout, _ = captureCLI(t, "doctor", "--json", "--project-root", repo, "--devmap-bin", devmapBin)
	var postDoctor doctorReport
	if err := json.Unmarshal([]byte(stdout), &postDoctor); err != nil {
		t.Fatalf("decode post-migration doctor: %v\nstdout=%s", err, stdout)
	}
	if postDoctor.DuplicateMCPRegistrationWarning != "" {
		t.Fatalf("expected no duplicate MCP warning after migration, got %q", postDoctor.DuplicateMCPRegistrationWarning)
	}
	if postDoctor.DuplicateClaudeSkillsWarning != "" {
		t.Fatalf("expected no duplicate skills warning after migration, got %q", postDoctor.DuplicateClaudeSkillsWarning)
	}
}

func TestMigrateClaudePluginRefusesWhenPluginDisabled(t *testing.T) {
	devmapBin := findBuiltDevmap(t)
	home := t.TempDir()
	repo := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("CLAUDE_CONFIG_DIR", "")
	t.Setenv("DEVMAP_HOME", "")

	writeFakeClaudePlugin(t, home, false)
	code, _, stderr := captureCLI(t, "migrate", "claude-plugin", "--apply", "--project-root", repo, "--devmap-bin", devmapBin)
	if code == 0 {
		t.Fatalf("expected non-zero exit when plugin is disabled")
	}
	if !strings.Contains(stderr, "not installed and enabled") {
		t.Fatalf("expected disabled plugin error message, got %q", stderr)
	}
}
