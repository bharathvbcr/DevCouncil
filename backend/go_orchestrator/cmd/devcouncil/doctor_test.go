package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestInspectStoreUninitializedDefaultPasses(t *testing.T) {
	root := t.TempDir()
	report := inspectStore(root, false)
	if !report.OK {
		t.Fatalf("expected OK=true for missing default store, got %+v", report)
	}
	if report.StoreStatus != "uninitialized" {
		t.Fatalf("expected store_status=uninitialized, got %q", report.StoreStatus)
	}
	if len(report.Problems) != 0 {
		t.Fatalf("expected no problems for uninitialized default store, got %v", report.Problems)
	}
	if len(report.Notes) == 0 || !strings.Contains(report.Notes[0], "not initialized") {
		t.Fatalf("expected informational note for uninitialized store, got %v", report.Notes)
	}
}

func TestInspectStoreRequireStoreFailsWhenMissing(t *testing.T) {
	root := t.TempDir()
	report := inspectStore(root, true)
	if report.OK {
		t.Fatalf("expected OK=false when requireStore=true and store is missing, got %+v", report)
	}
	if report.StoreStatus != "error" {
		t.Fatalf("expected store_status=error, got %q", report.StoreStatus)
	}
	if len(report.Problems) == 0 {
		t.Fatalf("expected problem for missing required store, got %+v", report)
	}
}

func TestInspectStoreConfiguredMissingFails(t *testing.T) {
	root := t.TempDir()
	cfgDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte("workbench.db: .devcouncil/custom.sqlite\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	report := inspectStore(root, false)
	if report.OK {
		t.Fatalf("expected OK=false when explicitly configured workbench.db is missing, got %+v", report)
	}
	if report.StoreStatus != "error" {
		t.Fatalf("expected store_status=error, got %q", report.StoreStatus)
	}
	if len(report.Problems) == 0 || !strings.Contains(report.Problems[0], "custom.sqlite") {
		t.Fatalf("expected problem naming custom.sqlite, got %v", report.Problems)
	}
}

func TestInspectStoreMisconfiguredWorkbenchDBFails(t *testing.T) {
	root := t.TempDir()
	cfgDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte("workbench.db: ../outside.sqlite\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	report := inspectStore(root, false)
	if report.OK {
		t.Fatalf("expected OK=false when workbench.db escapes .devcouncil/, got %+v", report)
	}
	if report.StoreStatus != "error" {
		t.Fatalf("expected store_status=error, got %q", report.StoreStatus)
	}
	if len(report.Problems) == 0 || !strings.Contains(report.Problems[0], "workbench.db") {
		t.Fatalf("expected workbench.db problem, got %v", report.Problems)
	}
}

func TestRunDoctorUninitializedExitsZeroAndStrictExitsOne(t *testing.T) {
	root := t.TempDir()
	if code := runDoctor([]string{"--json", "--project-root", root}); code != 0 {
		t.Fatalf("expected exit 0 for uninitialized default store, got %d", code)
	}
	if code := runDoctor([]string{"--json", "--strict", "--project-root", root}); code != 1 {
		t.Fatalf("expected exit 1 with --strict for missing default store, got %d", code)
	}
	if code := runDoctor([]string{"--json", "--require-store", "--project-root", root}); code != 1 {
		t.Fatalf("expected exit 1 with --require-store for missing default store, got %d", code)
	}
}
