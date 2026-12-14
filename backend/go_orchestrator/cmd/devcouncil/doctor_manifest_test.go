package main

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/components"
)

func TestInspectManifestReportsExactDiffsWithoutMutatingDisk(t *testing.T) {
	prefix := t.TempDir()
	workspace := t.TempDir()

	ext := ""
	if runtime.GOOS == "windows" {
		ext = ".exe"
	}
	binDir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		t.Fatal(err)
	}
	binPath := filepath.Join(binDir, "devmap"+ext)
	if err := os.WriteFile(binPath, []byte("devmap-v1"), 0o755); err != nil {
		t.Fatal(err)
	}
	aliasPath := filepath.Join(binDir, "dc-map"+ext)
	if err := os.Symlink(binPath, aliasPath); err != nil {
		if err := os.WriteFile(aliasPath, []byte("devmap-v1"), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	binSHA, err := components.FileSHA256(binPath)
	if err != nil {
		t.Fatal(err)
	}

	pluginDir := filepath.Join(prefix, "plugin")
	if err := os.MkdirAll(filepath.Join(pluginDir, "hooks"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "hooks", "hooks.json"), []byte(`{"hooks":{}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	pluginSHA, err := components.ComputePluginContentSHA256(pluginDir)
	if err != nil {
		t.Fatal(err)
	}

	skillFile := filepath.Join(workspace, ".claude", "skills", "devmap-explore", "SKILL.md")
	if err := os.MkdirAll(filepath.Dir(skillFile), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(skillFile, []byte("# skill v1\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	skillSHA, err := components.FileSHA256(skillFile)
	if err != nil {
		t.Fatal(err)
	}

	m := components.Manifest{
		SchemaVersion: components.ManifestSchemaVersion,
		Prefix:        prefix,
		Binaries: map[string]components.BinaryRecord{
			"devmap": {
				Binary:  "devmap",
				Path:    binPath,
				SHA256:  binSHA,
				Version: "0.2.5",
				Aliases: []string{"dc-map"},
			},
		},
		Plugins: map[string]components.PluginRecord{
			"claude-code:" + pluginDir: {
				Profile:       "claude-code",
				Dir:           pluginDir,
				Version:       "0.2.5",
				ContentSHA256: pluginSHA,
				Origin:        "install_record",
			},
		},
		Workspaces: map[string]components.WorkspaceRecord{
			workspace: {
				Path: workspace,
				SkillsHashes: map[string]string{
					".claude/skills/devmap-explore/SKILL.md": skillSHA,
				},
			},
		},
	}
	if err := components.SaveManifest(m); err != nil {
		t.Fatal(err)
	}

	clean := doctorReport{OK: true}
	inspectManifest(&clean, prefix, workspace)
	if !clean.OK || clean.ManifestStatus != "ok" || len(clean.ManifestDiffs) != 0 {
		t.Fatalf("expected clean manifest report, got ok=%v status=%q diffs=%v", clean.OK, clean.ManifestStatus, clean.ManifestDiffs)
	}

	// Drift binary, plugin, and workspace skill; verify read-only detection.
	if err := os.WriteFile(binPath, []byte("devmap-drifted"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "hooks", "hooks.json"), []byte(`{"hooks":{"drifted":true}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(skillFile, []byte("# skill drifted\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	mPath := components.ManifestPath(prefix)
	infoBefore, err := os.Stat(mPath)
	if err != nil {
		t.Fatal(err)
	}

	drifted := doctorReport{OK: true}
	inspectManifest(&drifted, prefix, workspace)
	if drifted.OK || drifted.ManifestStatus != "drifted" {
		t.Fatalf("expected drifted manifest report, got ok=%v status=%q", drifted.OK, drifted.ManifestStatus)
	}
	if len(drifted.ManifestDiffs) != 3 {
		t.Fatalf("expected 3 manifest diffs, got %d: %v", len(drifted.ManifestDiffs), drifted.ManifestDiffs)
	}
	joined := strings.Join(drifted.ManifestDiffs, "\n")
	for _, want := range []string{"binary devmap: sha256 mismatch", "plugin claude-code: content digest mismatch", "workspace skill .claude/skills/devmap-explore/SKILL.md: sha256 mismatch"} {
		if !strings.Contains(joined, want) {
			t.Errorf("expected diff containing %q, got:\n%s", want, joined)
		}
	}

	infoAfter, err := os.Stat(mPath)
	if err != nil {
		t.Fatal(err)
	}
	if !infoBefore.ModTime().Equal(infoAfter.ModTime()) {
		t.Fatalf("inspectManifest mutated %s", mPath)
	}
}
