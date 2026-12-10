package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func writeFakeDevmapDoctor(t *testing.T, dir, body string) string {
	t.Helper()
	path := filepath.Join(dir, "fake-devmap")
	if err := os.WriteFile(path, []byte("#!/bin/sh\n"+body+"\n"), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}
	return path
}

func TestInspectDevmapStoreSkipsWhenAbsent(t *testing.T) {
	root := t.TempDir()
	var report doctorReport
	inspectDevmapStore(t.Context(), root, &report)
	if report.DevmapDB != "" {
		t.Fatalf("expected empty DevmapDB when store is absent, got %q", report.DevmapDB)
	}
	if len(report.Problems) != 0 {
		t.Fatalf("expected no problems when devmap store is absent, got %v", report.Problems)
	}
	dbPath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
	if _, err := os.Stat(dbPath); !os.IsNotExist(err) {
		t.Fatalf("doctor must not create devmap.sqlite, stat err = %v", err)
	}
}

func TestInspectDevmapStoreReportsHealthyStore(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	dbPath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
	if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	if err := os.WriteFile(dbPath, []byte("placeholder"), 0o644); err != nil {
		t.Fatalf("write db: %v", err)
	}
	fakeBin := writeFakeDevmapDoctor(t, binDir, `echo '{"search_index_damaged":false,"search_index_warning":null}'`)
	t.Setenv("DEVMAP_BIN", fakeBin)

	var report doctorReport
	inspectDevmapStore(t.Context(), root, &report)
	if report.DevmapDB != dbPath {
		t.Fatalf("DevmapDB = %q, want %q", report.DevmapDB, dbPath)
	}
	if report.DevmapSearchIndexDamaged {
		t.Fatalf("expected DevmapSearchIndexDamaged=false")
	}
	if len(report.Problems) != 0 {
		t.Fatalf("expected no problems for healthy devmap store, got %v", report.Problems)
	}
}

func TestDoctorReportsCorruptDevmapFtsAndExitsOne(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	dbPath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
	if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	if err := os.WriteFile(dbPath, []byte("corrupt-fts"), 0o644); err != nil {
		t.Fatalf("write db: %v", err)
	}
	fakeBin := writeFakeDevmapDoctor(
		t,
		binDir,
		`echo '{"search_index_damaged":true,"search_index_warning":"the full-text index (nodes_fts) could not be read; rebuild the full-text index with devmap repair --fts"}'`,
	)
	t.Setenv("DEVMAP_BIN", fakeBin)

	report := inspectStore(root)
	if report.OK {
		t.Fatalf("expected report.OK=false on corrupt devmap FTS5 index")
	}
	if !report.DevmapSearchIndexDamaged {
		t.Fatalf("expected DevmapSearchIndexDamaged=true")
	}
	found := false
	for _, p := range report.Problems {
		if strings.Contains(p, "devmap search index") && strings.Contains(p, "devmap repair --fts") {
			found = true
			break
		}
	}
	if !found {
		t.Fatalf("expected FTS5 corruption problem in Problems, got %v", report.Problems)
	}

	code := runDoctor([]string{"--json", "--project-root", root})
	if code != 1 {
		t.Fatalf("runDoctor exit code = %d, want 1", code)
	}
}
