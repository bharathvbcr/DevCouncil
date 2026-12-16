package devmap

import (
	"context"
	"strings"
	"testing"
	"time"
)

func TestClientSeedDecodesReportAndValidatesFrom(t *testing.T) {
	c := fake(t, map[string]string{
		"seed": `{"mode":"cow","method":"reflink","root":"/tmp/wt","source":"/tmp/main","db_path":"/tmp/wt/.devmap/devmap.sqlite","elapsed_ms":9}`,
	})
	rep, err := c.Seed(context.Background(), SeedOptions{
		From:    "/tmp/main",
		Timeout: 5 * time.Second,
	})
	if err != nil {
		t.Fatalf("Seed failed: %v", err)
	}
	if rep.Mode != "cow" || rep.Method != "reflink" || rep.DBPath != "/tmp/wt/.devmap/devmap.sqlite" {
		t.Errorf("unexpected seed report: %+v", rep)
	}
	rebasedClient := fake(t, map[string]string{
		"seed": `{"mode":"stacked","synced_files":12,"rebased_to_standalone":"/tmp/wt/.devmap/devmap.sqlite","elapsed_ms":15}`,
	})
	rebasedRep, err := rebasedClient.Seed(context.Background(), SeedOptions{
		Stacked: true,
		Timeout: 5 * time.Second,
	})
	if err != nil {
		t.Fatalf("stacked Seed failed: %v", err)
	}
	if rebasedRep.RebasedToStandalone != "/tmp/wt/.devmap/devmap.sqlite" {
		t.Errorf("RebasedToStandalone = %q, want /tmp/wt/.devmap/devmap.sqlite", rebasedRep.RebasedToStandalone)
	}
	for _, bad := range []string{"-from", "--stacked", "bad\npath"} {
		if _, err := c.Seed(context.Background(), SeedOptions{From: bad}); err == nil {
			t.Errorf("Seed(From=%q) succeeded, expected error", bad)
		}
	}
}

func TestClientBuildSeedFromRunsBuildWithSeedFromAndValidatesPath(t *testing.T) {
	c := fake(t, map[string]string{
		"manifest": `--graph-output`,
		"build":    `{"files_indexed": 4, "edges": 12}`,
		"status":   `{"generation_id": 2, "node_count": 10, "edge_count": 12, "is_fresh": true}`,
	})
	rep, err := c.BuildSeedFrom(context.Background(), "/tmp/main", 5*time.Second)
	if err != nil {
		t.Fatalf("BuildSeedFrom failed: %v", err)
	}
	if got, ok := rep.Stat("edges"); !ok || got != 12 {
		t.Errorf("expected edges=12, got %d (ok=%v)", got, ok)
	}
	if len(rep.Disagreements) != 0 {
		t.Errorf("unexpected disagreements: %v", rep.Disagreements)
	}
	for _, bad := range []string{"", "-x", "--seed", "a\nb"} {
		if _, err := c.BuildSeedFrom(context.Background(), bad, 5*time.Second); err == nil {
			t.Errorf("BuildSeedFrom(%q) succeeded, expected error", bad)
		} else if bad == "" && !strings.Contains(err.Error(), "empty") {
			t.Errorf("unexpected error for empty seedFrom: %v", err)
		}
	}
}
