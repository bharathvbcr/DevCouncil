package verify_test

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestRunnerAttestationHandlesRedirectsPipesPytestQQAndJSRunners(t *testing.T) {
	blocked := []struct {
		name string
		cmd  string
		out  verify.CommandOutcome
	}{
		{
			name: "pytest with 2>&1 early exit (empty)",
			cmd:  "pytest tests/test_empty.py 2>&1",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "", OutputCaptured: true},
		},
		{
			name: "pytest with 2>&1 missing summary footer",
			cmd:  "pytest tests/test_empty.py 2>&1",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "collected 1 item\n", OutputCaptured: true},
		},
		{
			name: "pytest piped to cat with no summary",
			cmd:  "pytest tests/test_empty.py | cat",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "..\n", OutputCaptured: true},
		},
		{
			name: "pytest stdout redirected to /dev/null fails closed",
			cmd:  "pytest tests/test_ok.py > /dev/null",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "=== 1 passed in 0.01s ===\n", OutputCaptured: true},
		},
		{
			name: "pytest stdout redirected to file fails closed",
			cmd:  "pytest tests/test_ok.py > out.log",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "=== 1 passed in 0.01s ===\n", OutputCaptured: true},
		},
		{
			name: "pytest combined redirect &>/dev/null fails closed",
			cmd:  "pytest tests/test_ok.py &>/dev/null",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "=== 1 passed in 0.01s ===\n", OutputCaptured: true},
		},
		{
			name: "pytest -qq with non-empty output lacking summary fails",
			cmd:  "pytest -qq tests/test_empty.py",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: ".\n", OutputCaptured: true},
		},
		{
			name: "npm test zero passing",
			cmd:  "npm test",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "Tests: 0 passed, 0 total\n", OutputCaptured: true},
		},
		{
			name: "pnpm test empty output",
			cmd:  "pnpm test",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "", OutputCaptured: true},
		},
		{
			name: "yarn test no tests found",
			cmd:  "yarn test",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "No tests found, exiting with code 0\n", OutputCaptured: true},
		},
		{
			name: "vitest zero passing",
			cmd:  "vitest run",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: " Test Files  0 passed (0)\n      Tests  0 passed (0)\n", OutputCaptured: true},
		},
		{
			name: "jest zero passing",
			cmd:  "npx jest",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "Test Suites: 0 total\nTests:       0 total\n", OutputCaptured: true},
		},
		{
			name: "bun test zero pass",
			cmd:  "bun test",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: " 0 pass\n 0 fail\nRan 0 tests\n", OutputCaptured: true},
		},
	}

	for _, tc := range blocked {
		t.Run("blocked/"+tc.name, func(t *testing.T) {
			gaps := verify.RunVerificationCommands("TASK-HARDEN-CMD", []string{tc.cmd}, func(string) verify.CommandOutcome {
				return tc.out
			})
			if len(gaps) != 1 || gaps[0].GapType != "unattested_test_run" || !gaps[0].Blocking {
				t.Fatalf("expected 1 blocking unattested_test_run gap, got %+v", gaps)
			}
		})
	}

	passing := []struct {
		name string
		cmd  string
		out  verify.CommandOutcome
	}{
		{
			name: "pytest with 2>&1 and valid summary",
			cmd:  "pytest tests/test_ok.py 2>&1",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "=== 2 passed in 0.04s ===\n", OutputCaptured: true},
		},
		{
			name: "pytest piped to tee with valid summary",
			cmd:  "pytest tests/test_ok.py 2>&1 | tee /tmp/out.log",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "2 passed in 0.04s\n", OutputCaptured: true},
		},
		{
			name: "pytest -qq with explicit summary footer",
			cmd:  "pytest -qq tests/test_ok.py",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "2 passed in 0.02s\n", OutputCaptured: true},
		},
		{
			name: "vitest with ANSI colors and passing tests",
			cmd:  "vitest run",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: " Test Files  1 passed (1)\n      Tests  \x1b[32m3 passed\x1b[39m (3)\n", OutputCaptured: true},
		},
		{
			name: "jest with passing tests",
			cmd:  "jest",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "Test Suites: 1 passed, 1 total\nTests:       4 passed, 4 total\n", OutputCaptured: true},
		},
		{
			name: "bun test with passing tests",
			cmd:  "bun test",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: " 5 pass\n 0 fail\nRan 5 tests across 1 file. [4.00ms]\n", OutputCaptured: true},
		},
		{
			name: "npm test running vitest",
			cmd:  "npm test",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "      Tests  2 passed (2)\n", OutputCaptured: true},
		},
		{
			name: "pnpm test running mocha",
			cmd:  "pnpm test",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "  3 passing (12ms)\n", OutputCaptured: true},
		},
		{
			name: "yarn test running node --test",
			cmd:  "yarn test",
			out:  verify.CommandOutcome{ExitCode: 0, Stdout: "ℹ tests 2\nℹ pass 2\nℹ fail 0\n", OutputCaptured: true},
		},
	}

	for _, tc := range passing {
		t.Run("passing/"+tc.name, func(t *testing.T) {
			gaps := verify.RunVerificationCommands("TASK-HARDEN-PASS", []string{tc.cmd}, func(string) verify.CommandOutcome {
				return tc.out
			})
			if len(gaps) != 0 {
				t.Fatalf("expected 0 gaps for passing case %q, got %+v", tc.cmd, gaps)
			}
		})
	}
}

func TestUnsupportedLanguageDegradesWhileDocsDoNot(t *testing.T) {
	dcBin := testsupport.DCVerify(t)
	root := t.TempDir()

	// Modifying scripts/deploy.sh or lib/helper.rb must degrade verdict.
	for _, tc := range []struct {
		path string
		body string
	}{
		{"scripts/deploy.sh", "#!/usr/bin/env bash\necho ok\n"},
		{"lib/helper.rb", "def helper\n  1\nend\n"},
	} {
		t.Run(tc.path, func(t *testing.T) {
			lines := strings.Split(strings.TrimSuffix(tc.body, "\n"), "\n")
			diffBody := ""
			for _, l := range lines {
				diffBody += "+" + l + "\n"
			}
			in := verify.Input{
				Root: root,
				Task: &store.Task{
					ID:           "TASK-UNSUP",
					PlannedFiles: []dc.PlannedFile{{Path: tc.path, AllowedChange: dc.ChangeCreate}},
				},
				GateMode:     "enforce",
				ChangedFiles: []string{tc.path},
				DiffContent: "diff --git a/" + tc.path + " b/" + tc.path + "\n" +
					"new file mode 100644\n--- /dev/null\n+++ b/" + tc.path + "\n@@ -0,0 +1," + string(rune('0'+len(lines))) + " @@\n" +
					diffBody,
				WorkPresent: true,
				Commands:    []string{"go test ./..."},
				RunCommand:  func(string) verify.CommandOutcome { return verify.CommandOutcome{ExitCode: 0} },
				Rigor:       dcverify.New(dcBin, root),
			}
			gaps, meta := verify.Run(context.Background(), in)
			res := verify.ToMCP("TASK-UNSUP", gaps, meta)
			if res.Status != "degraded" || res.Passed {
				t.Fatalf("%s: expected degraded/passed=false, got status=%q passed=%v degraded=%v",
					tc.path, res.Status, res.Passed, res.DegradedReasons)
			}
		})
	}

	// Modifying README.md must NOT trigger UnsupportedLanguage degradation.
	in := verify.Input{
		Root: root,
		Task: &store.Task{
			ID:           "TASK-DOC",
			PlannedFiles: []dc.PlannedFile{{Path: "README.md", AllowedChange: dc.ChangeCreate}},
		},
		GateMode:     "enforce",
		ChangedFiles: []string{"README.md"},
		DiffContent:  "diff --git a/README.md b/README.md\nnew file mode 100644\n--- /dev/null\n+++ b/README.md\n@@ -0,0 +1 @@\n+# Docs\n",
		WorkPresent:  true,
		Rigor:        dcverify.New(dcBin, root),
	}
	gaps, meta := verify.Run(context.Background(), in)
	res := verify.ToMCP("TASK-DOC", gaps, meta)
	if res.Status != "verified" || !res.Passed {
		t.Fatalf("README.md: expected verified/passed=true, got status=%q passed=%v degraded=%v gaps=%+v",
			res.Status, res.Passed, res.DegradedReasons, gaps)
	}
}

func TestAllowStubBlocksInEnforceWithoutSignedWaiverAndPassesWhenSigned(t *testing.T) {
	dcBin := testsupport.DCVerify(t)
	root := t.TempDir()

	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}

	diff := `diff --git a/src/auth.rs b/src/auth.rs
new file mode 100644
--- /dev/null
+++ b/src/auth.rs
@@ -0,0 +1,2 @@
+// allow-stub: deferred to TASK-2
+pub fn auth() { todo!() }
`
	baseInput := func(gateMode string) verify.Input {
		return verify.Input{
			Root: root,
			Task: &store.Task{
				ID:           "TASK-WAIVER",
				PlannedFiles: []dc.PlannedFile{{Path: "src/auth.rs", AllowedChange: dc.ChangeCreate}},
			},
			GateMode:     gateMode,
			ChangedFiles: []string{"src/auth.rs"},
			DiffContent:  diff,
			WorkPresent:  true,
			Commands:     []string{"cargo test"},
			RunCommand:   func(string) verify.CommandOutcome { return verify.CommandOutcome{ExitCode: 0} },
			Rigor:        dcverify.New(dcBin, root),
		}
	}

	// 1. Enforce mode without signed waiver -> blocked.
	gaps, meta := verify.Run(context.Background(), baseInput("enforce"))
	res := verify.ToMCP("TASK-WAIVER", gaps, meta)
	if res.Status != "blocked" || res.Passed {
		t.Fatalf("unwaived allow-stub in enforce must block, got status=%q passed=%v gaps=%+v", res.Status, res.Passed, gaps)
	}

	// 2. Advisory mode without signed waiver -> non-blocking (backward compatible).
	advGaps, advMeta := verify.Run(context.Background(), baseInput("advisory"))
	advRes := verify.ToMCP("TASK-WAIVER", advGaps, advMeta)
	if advRes.Status != "verified" || !advRes.Passed {
		t.Fatalf("allow-stub in advisory mode should remain non-blocking, got status=%q passed=%v gaps=%+v", advRes.Status, advRes.Passed, advGaps)
	}

	// 3. Enforce mode WITH valid out-of-band signed waiver -> verified.
	if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
		t.Fatal(err)
	}
	signersJSON, _ := json.Marshal(map[string]any{
		"signers": []map[string]string{
			{"key_id": "lead-1", "public_key": base64.StdEncoding.EncodeToString(pub)},
		},
	})
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(dc.ReviewSignersRel)), signersJSON, 0o600); err != nil {
		t.Fatal(err)
	}
	waiver := dc.StubWaiver{TaskID: "TASK-WAIVER", Path: "src/auth.rs", Reason: "deferred to TASK-2"}
	if err := waiver.Sign("lead-1", priv); err != nil {
		t.Fatal(err)
	}
	waiversJSON, _ := json.Marshal(dc.StubWaiverSet{Waivers: []dc.StubWaiver{waiver}})
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(dc.StubWaiversRel)), waiversJSON, 0o600); err != nil {
		t.Fatal(err)
	}
	signedGaps, signedMeta := verify.Run(context.Background(), baseInput("enforce"))
	signedRes := verify.ToMCP("TASK-WAIVER", signedGaps, signedMeta)
	if signedRes.Status != "verified" || !signedRes.Passed {
		t.Fatalf("signed waiver in enforce should allow stub, got status=%q passed=%v gaps=%+v", signedRes.Status, signedRes.Passed, signedGaps)
	}
}

func TestTrivialTrueCommandCannotDischargeTestCriteriaAndCoarseProofDegrades(t *testing.T) {
	for _, method := range []dc.VerificationMethod{dc.VerifyUnitTest, dc.VerifyIntegrationTest} {
		t.Run("true_rejected/"+string(method), func(t *testing.T) {
			in := verify.Input{
				Task: &store.Task{
					ID:                     "TASK-TRUE",
					RequirementIDs:         []string{"REQ-1"},
					AcceptanceCriterionIDs: []string{"AC-1"},
					PlannedFiles:           []dc.PlannedFile{{Path: "src/a.go", AllowedChange: dc.ChangeModify}},
					AllowedCommands:        []string{"true"},
				},
				GateMode:     "enforce",
				AllowNoRigor: true,
				ChangedFiles: []string{"src/a.go"},
				DiffContent:  "diff --git a/src/a.go b/src/a.go\n",
				WorkPresent:  true,
				RunCommand:   func(string) verify.CommandOutcome { return verify.CommandOutcome{ExitCode: 0, OutputCaptured: true} },
				Requirements: store.LinkedRequirements{Requirements: []dc.Requirement{{
					ID: "REQ-1", Priority: dc.PriorityHigh, Source: dc.SourceUser,
					AcceptanceCriteria: []dc.AcceptanceCriterion{
						{ID: "AC-1", Description: "must pass real tests", Method: method, Required: true},
					},
				}}},
			}
			gaps, meta := verify.Run(context.Background(), in)
			res := verify.ToMCP("TASK-TRUE", gaps, meta)
			if res.Status != "blocked" || res.Passed {
				t.Fatalf("%s with allowed_commands=[true]: expected blocked, got status=%q passed=%v gaps=%+v",
					method, res.Status, res.Passed, gaps)
			}
			unproven := gapsOfType(gaps, "acceptance_criteria_unproven")
			if len(unproven) != 1 || !unproven[0].Blocking {
				t.Fatalf("expected 1 blocking acceptance_criteria_unproven gap, got %+v", unproven)
			}
		})
	}

	// Unmapped unit_test in enforce mode fails closed with acceptance_criteria_unproven
	// even when an attested test runner ran (enforce mode refuses coarse task-command passes).
	in := verify.Input{
		Task: &store.Task{
			ID:                     "TASK-COARSE",
			RequirementIDs:         []string{"REQ-1"},
			AcceptanceCriterionIDs: []string{"AC-1"},
			PlannedFiles:           []dc.PlannedFile{{Path: "src/a.go", AllowedChange: dc.ChangeModify}},
			ExpectedTests:          []string{"go test ./..."},
		},
		GateMode:     "enforce",
		AllowNoRigor: true,
		ChangedFiles: []string{"src/a.go"},
		DiffContent:  "diff --git a/src/a.go b/src/a.go\n",
		WorkPresent:  true,
		RunCommand: func(string) verify.CommandOutcome {
			return verify.CommandOutcome{ExitCode: 0, Stdout: "ok  \texample.com/p\t0.01s\n", OutputCaptured: true}
		},
		Requirements: store.LinkedRequirements{Requirements: []dc.Requirement{{
			ID: "REQ-1", Priority: dc.PriorityHigh, Source: dc.SourceUser,
			AcceptanceCriteria: []dc.AcceptanceCriterion{
				{ID: "AC-1", Description: "unit tested", Method: dc.VerifyUnitTest, Required: true},
			},
		}}},
	}
	gaps, meta := verify.Run(context.Background(), in)
	res := verify.ToMCP("TASK-COARSE", gaps, meta)
	if res.Status != "blocked" || res.Passed {
		t.Fatalf("expected blocked verdict for unmapped unit_test in enforce mode, got status=%q passed=%v gaps=%+v",
			res.Status, res.Passed, gaps)
	}
	if unproven := gapsOfType(gaps, "acceptance_criteria_unproven"); len(unproven) != 1 || !unproven[0].Blocking {
		t.Fatalf("expected 1 blocking acceptance_criteria_unproven gap, got %+v", unproven)
	}

	// Non-enforce mode preserves coarse_acceptance_proof when an attested test runner passes.
	inAdv := in
	inAdv.GateMode = "advisory"
	advGaps, _ := verify.Run(context.Background(), inAdv)
	if coarse := gapsOfType(advGaps, "coarse_acceptance_proof"); len(coarse) != 1 {
		t.Fatalf("expected coarse_acceptance_proof in advisory mode, got %+v", advGaps)
	}

	// Mapped test_targets with an attested runner discharges cleanly in enforce mode.
	inMapped := in
	inMapped.Requirements = store.LinkedRequirements{Requirements: []dc.Requirement{{
		ID: "REQ-1", Priority: dc.PriorityHigh, Source: dc.SourceUser,
		AcceptanceCriteria: []dc.AcceptanceCriterion{
			{ID: "AC-1", Description: "unit tested", Method: dc.VerifyUnitTest, Required: true, TestTargets: []string{"go test ./..."}},
		},
	}}}
	mappedGaps, mappedMeta := verify.Run(context.Background(), inMapped)
	mappedRes := verify.ToMCP("TASK-COARSE", mappedGaps, mappedMeta)
	if mappedRes.Status != "verified" || !mappedRes.Passed || mappedRes.VerificationMode != "mapped_attestation" {
		t.Fatalf("expected mapped_attestation verified verdict, got status=%q passed=%v mode=%q gaps=%+v",
			mappedRes.Status, mappedRes.Passed, mappedRes.VerificationMode, mappedGaps)
	}
}

func TestEmptyCommandsAndCriteriaOnCodeChangesDegradesInEnforceMode(t *testing.T) {
	makeInput := func(gateMode, file string) verify.Input {
		return verify.Input{
			Task: &store.Task{
				ID:           "TASK-EMPTY-CMDS",
				PlannedFiles: []dc.PlannedFile{{Path: file, AllowedChange: dc.ChangeModify}},
			},
			GateMode:     gateMode,
			AllowNoRigor: true,
			ChangedFiles: []string{file},
			DiffContent:  "diff --git a/" + file + " b/" + file + "\n",
			WorkPresent:  true,
		}
	}

	// Code change in enforce mode with empty commands and empty criteria -> degraded.
	gaps, meta := verify.Run(context.Background(), makeInput("enforce", "src/app.go"))
	res := verify.ToMCP("TASK-EMPTY-CMDS", gaps, meta)
	if res.Status != "degraded" || res.Passed {
		t.Fatalf("code change with empty commands/criteria in enforce must degrade, got status=%q passed=%v reasons=%v",
			res.Status, res.Passed, res.DegradedReasons)
	}

	// Advisory mode remains backward compatible (verified).
	advGaps, advMeta := verify.Run(context.Background(), makeInput("advisory", "src/app.go"))
	advRes := verify.ToMCP("TASK-EMPTY-CMDS", advGaps, advMeta)
	if advRes.Status != "verified" || !advRes.Passed {
		t.Fatalf("advisory mode should remain verified, got status=%q passed=%v", advRes.Status, advRes.Passed)
	}

	// Non-code documentation change in enforce mode remains verified.
	docGaps, docMeta := verify.Run(context.Background(), makeInput("enforce", "README.md"))
	docRes := verify.ToMCP("TASK-EMPTY-CMDS", docGaps, docMeta)
	if docRes.Status != "verified" || !docRes.Passed {
		t.Fatalf("non-code doc change should remain verified, got status=%q passed=%v reasons=%v",
			docRes.Status, docRes.Passed, docRes.DegradedReasons)
	}
}
