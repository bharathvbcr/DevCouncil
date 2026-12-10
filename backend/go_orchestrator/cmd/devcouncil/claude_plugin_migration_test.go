package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func setupEnabledClaudePlugin(t *testing.T, home string) string {
	t.Helper()
	pluginDir := filepath.Join(home, ".claude", "plugins", "cache", "devmap-local", "devmap", "0.2.5")
	if err := os.MkdirAll(filepath.Join(pluginDir, "skills"), 0o755); err != nil {
		t.Fatalf("mkdir plugin dir: %v", err)
	}
	mcpJSON := `{"mcpServers":{"devmap":{"type":"stdio","command":"/opt/bin/devmap","args":["mcp"]}}}`
	if err := os.WriteFile(filepath.Join(pluginDir, ".mcp.json"), []byte(mcpJSON), 0o644); err != nil {
		t.Fatalf("write plugin .mcp.json: %v", err)
	}
	for _, name := range []string{"devmap", "devmap-exploring", "devmap-debugging", "devmap-impact", "devmap-refactoring"} {
		skillDir := filepath.Join(pluginDir, "skills", name)
		if err := os.MkdirAll(skillDir, 0o755); err != nil {
			t.Fatalf("mkdir skill %s: %v", name, err)
		}
		if err := os.WriteFile(filepath.Join(skillDir, "SKILL.md"), []byte("# "+name+"\n"), 0o644); err != nil {
			t.Fatalf("write skill %s: %v", name, err)
		}
	}
	installed := map[string]any{
		"version": 2,
		"plugins": map[string]any{
			"devmap@devmap-local": []map[string]any{{
				"scope":       "user",
				"installPath": pluginDir,
				"version":     "0.2.5",
			}},
		},
	}
	rawInstalled, _ := json.Marshal(installed)
	if err := os.WriteFile(filepath.Join(home, ".claude", "plugins", "installed_plugins.json"), rawInstalled, 0o644); err != nil {
		t.Fatalf("write installed_plugins.json: %v", err)
	}
	settings := `{"enabledPlugins":{"devmap@devmap-local":true}}`
	if err := os.WriteFile(filepath.Join(home, ".claude", "settings.json"), []byte(settings), 0o644); err != nil {
		t.Fatalf("write settings.json: %v", err)
	}
	return pluginDir
}

func TestClaudePluginMigrationRetiresDuplicatesAndAlignsDoctor(t *testing.T) {
	home, repo := integrateEnv(t)

	// Step 1: apply project-scope Claude integration before the plugin is enabled.
	if code, stdout, stderr := runDispatch(t, "integrate", "claude", "--apply", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("initial apply: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if _, err := os.Stat(filepath.Join(repo, ".claude", "skills", "devmap", "SKILL.md")); err != nil {
		t.Fatalf("expected initial project skill: %v", err)
	}

	// Step 2: enable the DevMap Claude plugin.
	setupEnabledClaudePlugin(t, home)

	// Before cleanup: `devcouncil integrate claude --check` exits 1 and names `.mcp.json` and the 5 skills.
	code, stdout, stderr := runDispatch(t, "integrate", "claude", "--check", "--project-root", repo,
		"--devmap-command", testDevmapCommand)
	if code != 1 {
		t.Fatalf("check before cleanup: exit %d, want 1\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if !strings.Contains(stdout, `".mcp.json": "drift"`) {
		t.Fatalf("expected .mcp.json drift in receipt:\n%s", stdout)
	}
	if !strings.Contains(stdout, `".claude/skills/devmap/SKILL.md": "drift"`) {
		t.Fatalf("expected duplicate skill drift in receipt:\n%s", stdout)
	}

	// Before cleanup: `devcouncil doctor --json` surfaces both duplicate MCP and duplicate skills warnings.
	docCode, docOut, docErr := runDispatch(t, "doctor", "--json", "--project-root", repo)
	if docCode != 1 {
		t.Fatalf("doctor before cleanup: exit %d, want 1\nstdout=%s\nstderr=%s", docCode, docOut, docErr)
	}
	var beforeReport doctorReport
	if err := json.Unmarshal([]byte(docOut), &beforeReport); err != nil {
		t.Fatalf("decode doctor before: %v\nstdout=%s", err, docOut)
	}
	joinedBefore := strings.Join(beforeReport.Problems, "\n")
	if !strings.Contains(joinedBefore, "registered more than once") {
		t.Fatalf("expected duplicate MCP warning in devcouncil doctor problems:\n%s", joinedBefore)
	}
	if !strings.Contains(joinedBefore, "duplicate Claude project skill") {
		t.Fatalf("expected duplicate skills warning in devcouncil doctor problems:\n%s", joinedBefore)
	}

	// Step 3: apply again to retire self-owned `.mcp.json` entry and all 5 skills while preserving `devcouncil`.
	if code, stdout, stderr := runDispatch(t, "integrate", "claude", "--apply", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("migration apply: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	mcpBytes, err := os.ReadFile(filepath.Join(repo, ".mcp.json"))
	if err != nil {
		t.Fatalf("read .mcp.json: %v", err)
	}
	var mcpDoc map[string]map[string]any
	if err := json.Unmarshal(mcpBytes, &mcpDoc); err != nil {
		t.Fatalf("parse .mcp.json: %v", err)
	}
	if _, hasDevmap := mcpDoc["mcpServers"]["devmap"]; hasDevmap {
		t.Fatalf("expected self-owned devmap entry to be retired from .mcp.json: %s", mcpBytes)
	}
	if _, hasDevcouncil := mcpDoc["mcpServers"]["devcouncil"]; !hasDevcouncil {
		t.Fatalf("expected sibling devcouncil server to survive in .mcp.json: %s", mcpBytes)
	}
	if _, err := os.Stat(filepath.Join(repo, ".claude", "skills", "devmap", "SKILL.md")); !os.IsNotExist(err) {
		t.Fatalf("expected retired project skill to be removed, err=%v", err)
	}

	// Step 4: after cleanup, `devcouncil integrate claude --check` exits 0.
	code, stdout, stderr = runDispatch(t, "integrate", "claude", "--check", "--project-root", repo,
		"--devmap-command", testDevmapCommand)
	if code != 0 {
		t.Fatalf("check after cleanup: exit %d, want 0\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}

	// After cleanup: `devcouncil doctor --json` has neither duplicate MCP nor duplicate skills warnings.
	_, docAfterOut, _ := runDispatch(t, "doctor", "--json", "--project-root", repo)
	var afterReport doctorReport
	if err := json.Unmarshal([]byte(docAfterOut), &afterReport); err != nil {
		t.Fatalf("decode doctor after: %v\nstdout=%s", err, docAfterOut)
	}
	joinedAfter := strings.Join(afterReport.Problems, "\n")
	if strings.Contains(joinedAfter, "registered more than once") || strings.Contains(joinedAfter, "duplicate Claude project skill") {
		t.Fatalf("expected clean Claude integration in devcouncil doctor after migration:\n%s", joinedAfter)
	}
}

func TestClaudePluginMigrationPreservesCustomPinAndModifiedSkill(t *testing.T) {
	home, repo := integrateEnv(t)

	// Install project integration first so `.devcouncil-skills.json` exists.
	if code, stdout, stderr := runDispatch(t, "integrate", "claude", "--apply", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("initial apply: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}

	// Customize `.mcp.json` with a foreign `--root /other/repo` pin and edit one skill locally.
	customMCP := `{"mcpServers":{"devmap":{"type":"stdio","command":"/opt/bin/devmap","args":["--root","/other/repo","mcp"]}}}`
	if err := os.WriteFile(filepath.Join(repo, ".mcp.json"), []byte(customMCP), 0o644); err != nil {
		t.Fatalf("write custom .mcp.json: %v", err)
	}
	modifiedSkill := filepath.Join(repo, ".claude", "skills", "devmap-impact", "SKILL.md")
	if err := os.WriteFile(modifiedSkill, []byte("# Hand edited\n"), 0o644); err != nil {
		t.Fatalf("write modified skill: %v", err)
	}

	setupEnabledClaudePlugin(t, home)

	// Apply retires the 4 unmodified skills, preserves the custom pin and modified skill.
	if code, stdout, stderr := runDispatch(t, "integrate", "claude", "--apply", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("apply with custom artifacts: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	gotSkill, err := os.ReadFile(modifiedSkill)
	if err != nil || string(gotSkill) != "# Hand edited\n" {
		t.Fatalf("modified skill must be preserved, got %q err=%v", gotSkill, err)
	}
	mcpBytes, _ := os.ReadFile(filepath.Join(repo, ".mcp.json"))
	if !strings.Contains(string(mcpBytes), "/other/repo") {
		t.Fatalf("custom pin must be preserved in .mcp.json: %s", mcpBytes)
	}

	// `--check` exits 1 and marks both `.mcp.json` and the modified skill as `needs_attention`.
	code, stdout, stderr := runDispatch(t, "integrate", "claude", "--check", "--project-root", repo,
		"--devmap-command", testDevmapCommand)
	if code != 1 {
		t.Fatalf("check with retained artifacts: exit %d, want 1\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if !strings.Contains(stdout, `".mcp.json": "needs_attention"`) {
		t.Fatalf("expected .mcp.json needs_attention:\n%s", stdout)
	}
	if !strings.Contains(stdout, `".claude/skills/devmap-impact/SKILL.md": "needs_attention"`) {
		t.Fatalf("expected modified skill needs_attention:\n%s", stdout)
	}
}
