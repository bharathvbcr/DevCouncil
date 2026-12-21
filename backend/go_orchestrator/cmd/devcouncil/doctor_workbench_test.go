package main

import (
	"context"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
)

func TestDoctorReportsEnvOriginUnderDevCouncilStateDir(t *testing.T) {
	root := t.TempDir()
	stateDir := t.TempDir()
	t.Setenv(gatescfg.WorkbenchStateDirEnv, stateDir)

	report := inspectLocalStore(context.Background(), root, false)
	if report.DBOrigin != gatescfg.OriginEnv {
		t.Fatalf("DBOrigin = %q, want %q", report.DBOrigin, gatescfg.OriginEnv)
	}
	if !strings.HasPrefix(report.WorkbenchDB, stateDir) {
		t.Fatalf("WorkbenchDB = %q, want prefix %q", report.WorkbenchDB, stateDir)
	}
	if filepath.Base(report.WorkbenchDB) != "state.sqlite" {
		t.Fatalf("WorkbenchDB basename = %q, want state.sqlite", filepath.Base(report.WorkbenchDB))
	}
}
