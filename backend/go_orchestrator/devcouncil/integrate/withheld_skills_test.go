package integrate

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// TestClaudeWithheldSkillsInstallReceiptEndToEnd drives the real devmap binary
// with an enabled Dev Map Claude plugin that ships all 5 skills, verifying
// that integrate.Run withholds duplicate project skills, records
// Receipt.SkillsWithheld, and passes --check with zero drift.
func TestClaudeWithheldSkillsInstallReceiptEndToEnd(t *testing.T) {
	bin := devmapForTest(t)
	home := testsupport.IsolateHostConfig(t).Home
	root := newRepo(t)

	// Generate a real Dev Map Claude plugin bundle and place it at Claude's
	// plugin cache layout: ~/.claude/plugins/cache/<marketplace>/<plugin>/<version>.
	bundleDir := t.TempDir()
	cmd := exec.Command(bin, "claude", "plugin", "--out", bundleDir, "--binary", fakeDevmap)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("devmap claude plugin: %v\n%s", err, out)
	}
	pluginDir := filepath.Join(home, ".claude", "plugins", "cache", "devmap-local", "devmap", "0.2.5")
	mustMkdirAll(t, filepath.Dir(pluginDir))
	if err := os.Rename(filepath.Join(bundleDir, "devmap"), pluginDir); err != nil {
		t.Fatalf("install plugin into cache: %v", err)
	}

	// Register the generated bundle as an enabled user-scope plugin.
	pluginsDir := filepath.Join(home, ".claude", "plugins")
	mustMkdirAll(t, pluginsDir)
	installedDoc, err := json.Marshal(map[string]any{
		"version": 2,
		"plugins": map[string]any{
			"devmap@devmap-local": []map[string]any{
				{"scope": "user", "installPath": pluginDir, "version": "0.2.5"},
			},
		},
	})
	if err != nil {
		t.Fatalf("marshal installed_plugins.json: %v", err)
	}
	if err := os.WriteFile(filepath.Join(pluginsDir, "installed_plugins.json"), installedDoc, 0o644); err != nil {
		t.Fatalf("write installed_plugins.json: %v", err)
	}
	settingsDoc, err := json.Marshal(map[string]any{
		"enabledPlugins": map[string]bool{
			"devmap@devmap-local": true,
		},
	})
	if err != nil {
		t.Fatalf("marshal settings.json: %v", err)
	}
	if err := os.WriteFile(filepath.Join(home, ".claude", "settings.json"), settingsDoc, 0o644); err != nil {
		t.Fatalf("write settings.json: %v", err)
	}

	// Apply integration: project skills must be withheld because the plugin ships them.
	receipt := apply(t, bin, root, "claude")
	if receipt.SkillsWithheld == "" {
		t.Fatalf("expected SkillsWithheld to be populated in receipt, got empty (notes=%v, files=%v)", receipt.Notes, receipt.Files)
	}
	if !strings.HasSuffix(filepath.ToSlash(receipt.SkillsWithheld), "/skills") {
		t.Errorf("SkillsWithheld = %q, want path ending in /skills", receipt.SkillsWithheld)
	}
	if _, err := os.Stat(filepath.Join(root, ".claude", "skills")); !os.IsNotExist(err) {
		t.Errorf("expected no project .claude/skills directory when plugin ships all skills, stat err=%v", err)
	}

	// Follow-up check must report zero drift and still record SkillsWithheld.
	checked, err := Run(Options{
		Root:          root,
		Host:          "claude",
		Mode:          ModeCheck,
		DevmapBin:     bin,
		SelfBin:       fakeSelf,
		DevmapCommand: fakeDevmap,
	})
	if err != nil {
		t.Fatalf("integrate claude --check: %v", err)
	}
	if checked.SkillsWithheld == "" {
		t.Errorf("check receipt omitted SkillsWithheld (notes=%v)", checked.Notes)
	}
	if drifted := checked.Drifted(); len(drifted) != 0 {
		t.Errorf("check after withheld-skills apply reported drift: %v (files=%v)", drifted, checked.Files)
	}
}
