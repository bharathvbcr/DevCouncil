package verify_test

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestRunCLIFailsClosedOnInvalidVerificationAndVerifyConfigUnderModeOff(t *testing.T) {
	cases := []struct {
		name        string
		body        string
		wantGapType string
	}{
		{
			name:        "invalid verification key under mode off",
			body:        "gates:\n  mode: off\nverification:\n  diff_coverage:\n    enforse: true\n",
			wantGapType: verify.VerificationConfigInvalid,
		},
		{
			name:        "retired execution key under mode off",
			body:        "gates:\n  mode: off\nexecution:\n  default_executor: claude\n",
			wantGapType: verify.VerificationConfigInvalid,
		},
		{
			name:        "block-list verify.env_allow under mode off",
			body:        "gates:\n  mode: off\nverify:\n  env_allow:\n    - FOO\n",
			wantGapType: verify.VerifyEnvConfigInvalid,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			cfgDir := filepath.Join(root, ".devcouncil")
			if err := os.MkdirAll(cfgDir, 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte(tc.body), 0o644); err != nil {
				t.Fatal(err)
			}

			client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
			t.Cleanup(client.Close)
			if _, err := client.ActiveLeases(context.Background()); err != nil {
				t.Fatal(err)
			}
			testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{ID: "TASK-CFG", Title: "cfg"})

			// 1. Via gatescfg.Load (the normal CLI path).
			snap := gatescfg.Load(root)
			if snap.VerificationOrigin != gatescfg.OriginInvalid || snap.VerificationMode != gatescfg.ModeEnforce {
				t.Fatalf("gatescfg.Load = %+v, want enforce/invalid", snap)
			}
			gate := verify.GateState{
				Mode:       snap.VerificationMode,
				Origin:     snap.VerificationOrigin,
				ConfigPath: snap.ConfigPath,
				Error:      snap.Error,
			}
			code, stdout, _ := runCLIOutput(t, client, "TASK-CFG", root, gate, true)
			if code != 1 {
				t.Fatalf("RunCLI via gatescfg exit = %d, want 1\nstdout=%s", code, stdout)
			}
			env := decodeEnvelope(t, stdout)
			if env["ok"] != false {
				t.Fatalf("env.ok = %v, want false: %v", env["ok"], env)
			}
			tasks, _ := env["tasks"].([]any)
			if len(tasks) != 1 {
				t.Fatalf("tasks = %v, want 1 entry", env["tasks"])
			}
			taskEntry, _ := tasks[0].(map[string]any)
			if taskEntry["status"] != "blocked" {
				t.Fatalf("task status = %v, want blocked: %v", taskEntry["status"], taskEntry)
			}
			assertHasBlockingGapType(t, taskEntry, tc.wantGapType)

			// 2. Direct RunCLI with GateState{Mode: "off"} (e.g. --mode off override).
			codeDirect, stdoutDirect, _ := runCLIOutput(t, client, "TASK-CFG", root, verify.GateState{Mode: "off"}, true)
			if codeDirect != 1 {
				t.Fatalf("direct RunCLI with mode off exit = %d, want 1\nstdout=%s", codeDirect, stdoutDirect)
			}
			envDirect := decodeEnvelope(t, stdoutDirect)
			tasksDirect, _ := envDirect["tasks"].([]any)
			if len(tasksDirect) != 1 {
				t.Fatalf("direct tasks = %v, want 1 entry", envDirect["tasks"])
			}
			taskEntryDirect, _ := tasksDirect[0].(map[string]any)
			if taskEntryDirect["status"] != "blocked" {
				t.Fatalf("direct task status = %v, want blocked: %v", taskEntryDirect["status"], taskEntryDirect)
			}
			assertHasBlockingGapType(t, taskEntryDirect, tc.wantGapType)
		})
	}
}

func TestRunCLISkipsAndExitsZeroForAbsentOrValidModeOffConfig(t *testing.T) {
	for name, body := range map[string]string{
		"absent config":        "",
		"valid gates.mode off": "gates:\n  mode: off\nverify:\n  env_allow: [FOO]\n",
	} {
		t.Run(name, func(t *testing.T) {
			root := t.TempDir()
			if body != "" {
				cfgDir := filepath.Join(root, ".devcouncil")
				if err := os.MkdirAll(cfgDir, 0o755); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte(body), 0o644); err != nil {
					t.Fatal(err)
				}
			}
			client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
			t.Cleanup(client.Close)
			if _, err := client.ActiveLeases(context.Background()); err != nil {
				t.Fatal(err)
			}
			testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{ID: "TASK-OFF", Title: "off"})

			snap := gatescfg.Load(root)
			gate := verify.GateState{
				Mode:       snap.VerificationMode,
				Origin:     snap.VerificationOrigin,
				ConfigPath: snap.ConfigPath,
				Error:      snap.Error,
			}
			code, stdout, _ := runCLIOutput(t, client, "TASK-OFF", root, gate, true)
			if code != 0 {
				t.Fatalf("RunCLI exit = %d, want 0\nstdout=%s", code, stdout)
			}
			env := decodeEnvelope(t, stdout)
			tasks, _ := env["tasks"].([]any)
			if len(tasks) != 1 {
				t.Fatalf("tasks = %v, want 1 entry", env["tasks"])
			}
			taskEntry, _ := tasks[0].(map[string]any)
			if taskEntry["status"] != "skipped" {
				t.Fatalf("task status = %v, want skipped: %v", taskEntry["status"], taskEntry)
			}
		})
	}
}

func assertHasBlockingGapType(t *testing.T, taskEntry map[string]any, wantGapType string) {
	t.Helper()
	gaps, _ := taskEntry["gaps"].([]any)
	for _, raw := range gaps {
		g, _ := raw.(map[string]any)
		if g["gap_type"] == wantGapType && g["blocking"] == true {
			return
		}
	}
	t.Fatalf("missing blocking gap %q in %v", wantGapType, taskEntry["gaps"])
}
