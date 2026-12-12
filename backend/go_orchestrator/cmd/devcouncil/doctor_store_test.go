// Absent-default-store doctor tests from PR #160; kept separate from doctor_test.go
// because that file is unix-only and these run on every platform.

package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestInspectStoreAbsentDefaultStoreAllowedUnderMCP(t *testing.T) {
	root := t.TempDir()

	// Under --mcp (allowAbsentDefaultStore=true), an absent default task store
	// does not mark the report failed.
	mcpReport := inspectStore(root, true)
	if !mcpReport.OK {
		t.Fatalf("expected OK=true when default store is absent under --mcp, got problems=%v", mcpReport.Problems)
	}
	if !mcpReport.storeAbsent {
		t.Fatalf("expected storeAbsent=true for absent default store under --mcp")
	}
	if len(mcpReport.Problems) != 0 {
		t.Fatalf("expected no problems for absent default store under --mcp, got %v", mcpReport.Problems)
	}

	// Without --mcp (allowAbsentDefaultStore=false), an absent default task
	// store still fails.
	plainReport := inspectStore(root, false)
	if plainReport.OK {
		t.Fatalf("expected OK=false when default store is absent without --mcp")
	}
	if len(plainReport.Problems) == 0 || !strings.Contains(plainReport.Problems[0], "no task store") {
		t.Fatalf("expected missing-store problem without --mcp, got %v", plainReport.Problems)
	}
}

func TestInspectStoreExplicitMissingStoreStillFailsUnderMCP(t *testing.T) {
	root := t.TempDir()
	cfgDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	cfg := "workbench:\n  db: .devcouncil/custom.sqlite\n"
	if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte(cfg), 0o644); err != nil {
		t.Fatal(err)
	}

	report := inspectStore(root, true)
	if report.OK {
		t.Fatalf("expected OK=false when explicit workbench.db is missing even under --mcp")
	}
	if len(report.Problems) == 0 || !strings.Contains(report.Problems[0], "no task store") {
		t.Fatalf("expected missing-store problem for explicit workbench.db, got %v", report.Problems)
	}
}

func TestInspectStoreGateConfigErrorStillFailsUnderMCP(t *testing.T) {
	root := t.TempDir()
	cfgDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	// Malformed YAML triggers snap.Error in gatescfg.Resolve.
	cfg := "gates: [\n"
	if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte(cfg), 0o644); err != nil {
		t.Fatal(err)
	}

	report := inspectStore(root, true)
	if report.OK {
		t.Fatalf("expected OK=false when gate config has an error even with absent default store")
	}
	if len(report.Problems) == 0 || !strings.Contains(report.Problems[0], "gate config:") {
		t.Fatalf("expected gate config problem, got %v", report.Problems)
	}
}
