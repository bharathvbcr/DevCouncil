package main

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func buildTestDevmapBinary(t *testing.T) string {
	t.Helper()
	// Locate the already-built devmap binary in rust/target/debug/devmap relative to repo root.
	wd, err := os.Getwd()
	if err != nil {
		t.Fatalf("getwd: %v", err)
	}
	repoRoot := filepath.Clean(filepath.Join(wd, "..", "..", "..", ".."))
	bin := filepath.Join(repoRoot, "rust", "target", "debug", "devmap")
	if _, err := os.Stat(bin); err != nil {
		t.Fatalf("devmap binary not found at %s (run `cargo build -p devmap-cli` first): %v", bin, err)
	}
	return bin
}

func seedDevmapRepo(t *testing.T, devmapBin string) (root, dbPath, ftsPath string) {
	t.Helper()
	root = t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "lib.rs"), []byte("pub fn alpha_symbol() -> i32 { 42 }\n"), 0o644); err != nil {
		t.Fatalf("write lib.rs: %v", err)
	}
	cmd := exec.Command(devmapBin, "--root", root, "build", ".")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("devmap build failed: %v\n%s", err, out)
	}
	dbPath = filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
	ftsPath = filepath.Join(root, ".devmap", "codeintel", "devmap.fts.sqlite")
	if _, err := os.Stat(dbPath); err != nil {
		t.Fatalf("expected devmap.sqlite at %s: %v", dbPath, err)
	}
	if _, err := os.Stat(ftsPath); err != nil {
		t.Fatalf("expected devmap.fts.sqlite at %s: %v", ftsPath, err)
	}
	return root, dbPath, ftsPath
}

func TestInspectDevmapStore_HealthyAndDamagedSidecarReadOnly(t *testing.T) {
	devmapBin := buildTestDevmapBinary(t)
	t.Setenv("DEVMAP_BIN", devmapBin)

	// 1. Healthy store + sidecar -> zero problems.
	root, dbPath, ftsPath := seedDevmapRepo(t, devmapBin)
	report := doctorReport{OK: true, Root: root}
	inspectDevmapStore(context.Background(), root, &report)
	if !report.OK || len(report.Problems) != 0 || report.SearchIndexDamaged {
		t.Fatalf("expected healthy devmap store, got ok=%v damaged=%v problems=%v",
			report.OK, report.SearchIndexDamaged, report.Problems)
	}

	// 2. Corrupt devmap.fts.sqlite -> SearchIndexDamaged=true, Problem names repair --fts, OK=false, devmap.sqlite untouched.
	dbBefore, err := os.ReadFile(dbPath)
	if err != nil {
		t.Fatalf("read devmap.sqlite before: %v", err)
	}
	if err := os.WriteFile(ftsPath, []byte("not-a-valid-sqlite-database"), 0o644); err != nil {
		t.Fatalf("corrupt fts sidecar: %v", err)
	}
	corruptReport := doctorReport{OK: true, Root: root}
	inspectDevmapStore(context.Background(), root, &corruptReport)
	if corruptReport.OK || !corruptReport.SearchIndexDamaged || len(corruptReport.Problems) == 0 {
		t.Fatalf("expected corrupt FTS sidecar to fail doctor, got ok=%v damaged=%v problems=%v",
			corruptReport.OK, corruptReport.SearchIndexDamaged, corruptReport.Problems)
	}
	joined := strings.Join(corruptReport.Problems, "\n")
	if !strings.Contains(joined, "devmap repair --fts") {
		t.Fatalf("expected problem to name `devmap repair --fts`, got: %s", joined)
	}
	dbAfter, err := os.ReadFile(dbPath)
	if err != nil {
		t.Fatalf("read devmap.sqlite after: %v", err)
	}
	if string(dbBefore) != string(dbAfter) {
		t.Fatalf("devcouncil doctor modified devmap.sqlite")
	}

	// 3. Missing devmap.fts.sqlite -> reported as damaged, AND doctor must NOT recreate it.
	if err := os.Remove(ftsPath); err != nil {
		t.Fatalf("remove fts sidecar: %v", err)
	}
	missingReport := doctorReport{OK: true, Root: root}
	inspectDevmapStore(context.Background(), root, &missingReport)
	if missingReport.OK || !missingReport.SearchIndexDamaged || len(missingReport.Problems) == 0 {
		t.Fatalf("expected missing FTS sidecar to fail doctor, got ok=%v damaged=%v problems=%v",
			missingReport.OK, missingReport.SearchIndexDamaged, missingReport.Problems)
	}
	if _, err := os.Stat(ftsPath); !os.IsNotExist(err) {
		t.Fatalf("devcouncil doctor must stay strictly read-only and never recreate %s", ftsPath)
	}

	// 4. Repo with no devmap store -> no problem, no files created.
	emptyRoot := t.TempDir()
	emptyReport := doctorReport{OK: true, Root: emptyRoot}
	inspectDevmapStore(context.Background(), emptyRoot, &emptyReport)
	if !emptyReport.OK || len(emptyReport.Problems) != 0 {
		t.Fatalf("expected no problems for repo without devmap store, got %+v", emptyReport)
	}
	if _, err := os.Stat(filepath.Join(emptyRoot, ".devmap")); !os.IsNotExist(err) {
		t.Fatalf("devcouncil doctor must not create .devmap in unindexed repo")
	}
}
