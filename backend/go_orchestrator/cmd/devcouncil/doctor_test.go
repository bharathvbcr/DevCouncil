package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/components"
)

func TestInspectDriftReportsReceiptPathSkewSkillsAndAgentsReadOnly(t *testing.T) {
	prefix := t.TempDir()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	installedDevmap := filepath.Join(bindir, "devmap")
	if err := os.WriteFile(installedDevmap, []byte("installed"), 0o755); err != nil {
		t.Fatal(err)
	}
	cargoDir := t.TempDir()
	shadowDevmap := filepath.Join(cargoDir, "devmap")
	if err := os.WriteFile(shadowDevmap, []byte("stale"), 0o755); err != nil {
		t.Fatal(err)
	}

	st, err := components.LoadState(prefix)
	if err != nil {
		t.Fatal(err)
	}
	st.Record("devmap", installedDevmap, components.Origin{
		Source: components.PublicGit,
		Ref:    "tag v0.0.1",
	})
	if err := components.SaveState(st); err != nil {
		t.Fatal(err)
	}

	ws := t.TempDir()
	// Plant drifted skills receipt and agents receipt.
	if err := os.WriteFile(
		filepath.Join(ws, ".devcouncil-skills.json"),
		[]byte(`{"schema":1,"files":{".claude/skills/devmap-explore/SKILL.md":"deadbeef"}}`),
		0o644,
	); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(
		filepath.Join(ws, ".devcouncil-agents.json"),
		[]byte(`{"schema":1,"files":{".agents/agents/devcouncil.md":"deadbeef"}}`),
		0o644,
	); err != nil {
		t.Fatal(err)
	}

	items := inspectDrift(ws, prefix, func(name string) (string, error) {
		if name == "devmap" || name == "devmap.exe" {
			return shadowDevmap, nil
		}
		return "", os.ErrNotExist
	})

	var kinds []string
	var remedies []string
	for _, item := range items {
		kinds = append(kinds, item.Kind)
		remedies = append(remedies, item.Remedy)
	}
	joinedKinds := strings.Join(kinds, ",")
	joinedRemedies := strings.Join(remedies, "\n")

	for _, wantKind := range []string{"path_skew", "component_receipt", "skills", "agents"} {
		if !strings.Contains(joinedKinds, wantKind) {
			t.Errorf("missing drift kind %q in %v", wantKind, items)
		}
	}
	for _, wantRemedy := range []string{"devcouncil install devmap", "devmap skills install", "devcouncil integrate antigravity --apply"} {
		if !strings.Contains(joinedRemedies, wantRemedy) {
			t.Errorf("missing remedy %q in:\n%s", wantRemedy, joinedRemedies)
		}
	}

	// Strictly read-only: no missing workspace files were created.
	if _, err := os.Stat(filepath.Join(ws, ".agents")); !os.IsNotExist(err) {
		t.Fatal("inspectDrift created .agents directory")
	}
}
