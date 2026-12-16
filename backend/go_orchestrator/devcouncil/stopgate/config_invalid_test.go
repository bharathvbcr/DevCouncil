package stopgate_test

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/stopgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestStopGateDeniesAllowWhenGateConfigIsInvalid(t *testing.T) {
	for name, body := range map[string]string{
		"typo key":                 "gates:\n  mod: enforce\n",
		"empty mode":               "gates:\n  mode:\n",
		"empty map":                "gates:\n  mode: {}\n",
		"nested map":               "gates:\n  mode:\n    nested: enforce\n",
		"invalid verification key": "gates:\n  mode: off\nverification:\n  diff_coverage:\n    enforse: true\n",
		"retired execution key":    "gates:\n  mode: off\nexecution:\n  default_executor: claude\n",
		"block-list verify.env":    "gates:\n  mode: off\nverify:\n  env_allow:\n    - FOO\n",
		"omitted gates bad verify": "verify:\n  env_allw: [FOO]\n",
	} {
		t.Run(name, func(t *testing.T) {
			root := t.TempDir()
			dir := filepath.Join(root, ".devcouncil")
			if err := os.MkdirAll(dir, 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(body), 0o644); err != nil {
				t.Fatal(err)
			}
			snap := gatescfg.Load(root)
			if snap.VerificationOrigin != gatescfg.OriginInvalid {
				t.Fatalf("expected OriginInvalid for %s, got %+v", name, snap)
			}
			out := stopgate.Run(context.Background(), stopgate.Input{
				Root:            root,
				TaskID:          "TASK-INVALID-CFG",
				GateMode:        snap.VerificationMode,
				GateOrigin:      snap.VerificationOrigin,
				GateConfigPath:  snap.ConfigPath,
				GateConfigError: snap.Error,
			})
			if out.Decision.Allow {
				t.Fatalf("stopgate.Run allowed stop with invalid gate config (%s): %+v", name, out.Decision)
			}
		})
	}
}

func TestStopGateDeniesAllowOnSkippedModeOffRun(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte("gates:\n  mode: off\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
	t.Cleanup(client.Close)
	if _, err := client.ActiveLeases(context.Background()); err != nil {
		t.Fatal(err)
	}
	testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{ID: "TASK-SKIP", Title: "skip"})

	snap := gatescfg.Load(root)
	if snap.VerificationMode != gatescfg.ModeOff || snap.VerificationOrigin != gatescfg.OriginConfig {
		t.Fatalf("expected off/config, got %+v", snap)
	}
	out := stopgate.Run(context.Background(), stopgate.Input{
		Root:            root,
		Store:           client,
		TaskID:          "TASK-SKIP",
		GateMode:        snap.VerificationMode,
		GateOrigin:      snap.VerificationOrigin,
		GateConfigPath:  snap.ConfigPath,
		GateConfigError: snap.Error,
	})
	d := out.Decision
	if d.Allow {
		t.Fatalf("stopgate.Run allowed unverified stop under mode off: %+v", d)
	}
	if d.StopDecision != "CONTINUE" {
		t.Errorf("StopDecision = %q, want CONTINUE", d.StopDecision)
	}
	if d.Status != "skipped" {
		t.Errorf("Status = %q, want skipped", d.Status)
	}
	if d.Reason != "verification skipped (gate mode off)" {
		t.Errorf("Reason = %q, want %q", d.Reason, "verification skipped (gate mode off)")
	}
	if !d.Skipped || d.SkipReason != "verification skipped (gate mode off)" {
		t.Errorf("Skipped=%v SkipReason=%q, want true / %q", d.Skipped, d.SkipReason, "verification skipped (gate mode off)")
	}
	if out.MCP.Passed || out.MCP.Status != "skipped" {
		t.Errorf("MCP = %+v, want Passed=false Status=skipped", out.MCP)
	}
}
