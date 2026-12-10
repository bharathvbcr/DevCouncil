package verify_test

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gating"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestLegacyCommandAdapterRejectsShellSyntaxAndQuietFlagsAtValidationTime(t *testing.T) {
	rejected := []struct {
		name string
		cmd  string
	}{
		{"redirect out", "pytest tests/ > /dev/null"},
		{"redirect err", "pytest tests/ 2>&1"},
		{"pipe", "go test ./... | cat"},
		{"and chain", "cd backend && pytest tests/"},
		{"semicolon chain", "echo hi; pytest tests/"},
		{"subshell", "(pytest tests/)"},
		{"command substitution", "pytest $(echo tests/)"},
		{"backtick substitution", "pytest `echo tests/`"},
		{"pytest -q", "pytest -q tests/"},
		{"pytest -qq", "pytest -qq tests/"},
		{"pytest --quiet", "pytest --quiet tests/"},
		{"cargo test --quiet", "cargo test --quiet"},
		{"sh -c wrapper", "sh -c 'pytest tests/'"},
		{"go test -list", "go test -list=. ./..."},
		{"pytest --collect-only", "pytest --collect-only tests/"},
	}

	for _, tc := range rejected {
		t.Run(tc.name, func(t *testing.T) {
			called := false
			gaps := verify.RunVerificationCommands("TASK-VAL", []string{tc.cmd}, func(string) verify.CommandOutcome {
				called = true
				return verify.CommandOutcome{ExitCode: 0}
			})
			if called {
				t.Fatalf("command %q was executed instead of rejected at validation time", tc.cmd)
			}
			if len(gaps) != 1 || gaps[0].GapType != "invalid_verification_command" || !gaps[0].Blocking {
				t.Fatalf("command %q: want 1 blocking invalid_verification_command, got %+v", tc.cmd, gaps)
			}
			if gating.MayDemote(gaps[0].GapType, gaps[0].Blocking) {
				t.Fatalf("invalid_verification_command must not be demotable")
			}
		})
	}
}

func TestStructuredRunnerDescriptorExecutesCustomWrapperDirectlyWithoutShell(t *testing.T) {
	root := t.TempDir()
	// Custom wrapper script that checks it received literal args without shell expansion.
	wrapper := filepath.Join(root, "custom-runner.sh")
	script := "#!/bin/sh\necho \"wrapper-ok:$1\"\n"
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	desc := dc.RunnerDescriptor{
		ID:     "custom-lint",
		Runner: wrapper,
		Args:   []string{"$NOT_EXPANDED"},
	}
	outcome := verify.DefaultRunDescriptor(context.Background(), root)(desc)
	if outcome.ExitCode != 0 {
		t.Fatalf("custom wrapper failed: %+v", outcome)
	}
	if strings.TrimSpace(outcome.Stdout) != "wrapper-ok:$NOT_EXPANDED" {
		t.Fatalf("stdout = %q, want literal $NOT_EXPANDED (no shell expansion)", outcome.Stdout)
	}
}

func TestStructuredTestReportParsersAndSelectorMatching(t *testing.T) {
	cases := []struct {
		name      string
		format    dc.ReportFormat
		payload   string
		wantMatch []string
		wantMiss  []string
		wantPass  int
		wantFail  int
	}{
		{
			name:   "go_test_json",
			format: dc.ReportFormatGoTestJSON,
			payload: strings.Join([]string{
				`{"Action":"run","Package":"example.com/auth","Test":"TestLogin"}`,
				`{"Action":"pass","Package":"example.com/auth","Test":"TestLogin/valid_token"}`,
				`{"Action":"pass","Package":"example.com/auth","Test":"TestLogin"}`,
				`{"Action":"skip","Package":"example.com/auth","Test":"TestSlow"}`,
				`{"Action":"pass","Package":"example.com/auth"}`,
			}, "\n"),
			wantMatch: []string{"TestLogin", "TestLogin/valid_token", "example.com/auth/TestLogin"},
			wantMiss:  []string{"TestSlow", "TestLogout"},
			wantPass:  2,
			wantFail:  0,
		},
		{
			name:   "junit_xml",
			format: dc.ReportFormatJUnitXML,
			payload: `<?xml version="1.0" encoding="utf-8"?>
<testsuites>
  <testsuite name="pytest" tests="2" failures="0" skipped="1">
    <testcase classname="tests.test_auth" name="test_valid_token" time="0.01"/>
    <testcase classname="tests.test_auth" name="test_skipped" time="0.00"><skipped/></testcase>
  </testsuite>
</testsuites>`,
			wantMatch: []string{"test_valid_token", "tests.test_auth::test_valid_token", "tests.test_auth.test_valid_token"},
			wantMiss:  []string{"test_skipped", "test_other"},
			wantPass:  1,
			wantFail:  0,
		},
		{
			name:   "cargo_json",
			format: dc.ReportFormatCargoJSON,
			payload: strings.Join([]string{
				`{"type":"suite","event":"started","test_count":2}`,
				`{"type":"test","event":"started","name":"auth::tests::valid_token"}`,
				`{"type":"test","event":"ok","name":"auth::tests::valid_token"}`,
				`{"type":"test","event":"ignored","name":"auth::tests::ignored_case"}`,
				`{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":1}`,
			}, "\n"),
			wantMatch: []string{"auth::tests::valid_token", "valid_token"},
			wantMiss:  []string{"auth::tests::ignored_case", "missing_test"},
			wantPass:  1,
			wantFail:  0,
		},
		{
			name:   "vitest_json",
			format: dc.ReportFormatVitestJSON,
			payload: `{
  "numTotalTests": 2,
  "numPassedTests": 1,
  "numFailedTests": 0,
  "success": true,
  "testResults": [
    {
      "name": "src/auth.test.ts",
      "assertionResults": [
        {"ancestorTitles": ["Auth"], "fullName": "Auth verifies valid token", "title": "verifies valid token", "status": "passed"},
        {"ancestorTitles": ["Auth"], "fullName": "Auth pending case", "title": "pending case", "status": "skipped"}
      ]
    }
  ]
}`,
			wantMatch: []string{"Auth verifies valid token", "verifies valid token"},
			wantMiss:  []string{"Auth pending case", "unrelated"},
			wantPass:  1,
			wantFail:  0,
		},
		{
			name:      "jest_json",
			format:    dc.ReportFormatJestJSON,
			payload:   `{"success":true,"testResults":[{"name":"auth.spec.js","assertionResults":[{"ancestorTitles":["JWT"],"fullName":"JWT accepts valid signature","title":"accepts valid signature","status":"passed"}]}]}`,
			wantMatch: []string{"JWT accepts valid signature", "accepts valid signature"},
			wantMiss:  []string{"JWT rejects expired"},
			wantPass:  1,
			wantFail:  0,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			rep, err := verify.ParseStructuredReport(tc.format, tc.name, []byte(tc.payload))
			if err != nil {
				t.Fatalf("ParseStructuredReport(%s): %v", tc.format, err)
			}
			if rep.PassedCount != tc.wantPass || rep.FailedCount != tc.wantFail {
				t.Fatalf("counts = (pass=%d fail=%d), want (pass=%d fail=%d)", rep.PassedCount, rep.FailedCount, tc.wantPass, tc.wantFail)
			}
			for _, sel := range tc.wantMatch {
				if !rep.MatchesSelector(sel) {
					t.Errorf("expected selector %q to match report %+v", sel, rep.Cases)
				}
			}
			for _, sel := range tc.wantMiss {
				if rep.MatchesSelector(sel) {
					t.Errorf("selector %q unexpectedly matched report %+v", sel, rep.Cases)
				}
			}
		})
	}
}

func TestPerCriterionProofBindingsRequireDirectReportEvidence(t *testing.T) {
	baseInput := func(criteria []dc.AcceptanceCriterion, checks []dc.RunnerDescriptor, outcomes map[string]verify.CommandOutcome) verify.Input {
		ids := make([]string, 0, len(criteria))
		for _, ac := range criteria {
			ids = append(ids, ac.ID)
		}
		return verify.Input{
			Task: &store.Task{
				ID:                     "TASK-BIND",
				RequirementIDs:         []string{"REQ-1"},
				AcceptanceCriterionIDs: ids,
				PlannedFiles:           []dc.PlannedFile{{Path: "src/auth.go", AllowedChange: dc.ChangeModify}},
				VerificationChecks:     checks,
			},
			GateMode:     "enforce",
			AllowNoRigor: true,
			ChangedFiles: []string{"src/auth.go"},
			DiffContent:  "diff --git a/src/auth.go b/src/auth.go\n",
			WorkPresent:  true,
			Requirements: store.LinkedRequirements{Requirements: []dc.Requirement{{
				ID:                 "REQ-1",
				Priority:           dc.PriorityHigh,
				Source:             dc.SourceUser,
				AcceptanceCriteria: criteria,
			}}},
			RunDescriptor: func(desc dc.RunnerDescriptor) verify.CommandOutcome {
				if out, ok := outcomes[desc.ID]; ok {
					return out
				}
				return verify.CommandOutcome{ExitCode: 0}
			},
		}
	}

	checks := []dc.RunnerDescriptor{
		{ID: "go-tests", Runner: "go", Args: []string{"test", "./..."}, ReportFormat: dc.ReportFormatGoTestJSON},
		{ID: "lint-vet", Runner: "go", Args: []string{"vet", "./..."}},
	}
	passingOutcomes := map[string]verify.CommandOutcome{
		"go-tests": {
			ExitCode:       0,
			ReportFormat:   dc.ReportFormatGoTestJSON,
			Stdout:         `{"Action":"pass","Package":"example.com/auth","Test":"TestVerifyToken"}` + "\n",
			OutputCaptured: true,
		},
		"lint-vet": {ExitCode: 0, CheckID: "lint-vet", OutputCaptured: true},
	}

	// 1. Unbound unit_test (no test_selectors) blocks even when tests pass.
	gaps, meta := verify.Run(context.Background(), baseInput(
		[]dc.AcceptanceCriterion{{ID: "AC-1", Description: "token check", Method: dc.VerifyUnitTest, Required: true}},
		checks, passingOutcomes,
	))
	if res := verify.ToMCP("TASK-BIND", gaps, meta); res.Passed || res.Status != "blocked" {
		t.Fatalf("unbound unit_test should block without coarse fallback: %+v", res)
	}

	// 2. Mismatched test_selector blocks even when unrelated tests pass.
	gaps, meta = verify.Run(context.Background(), baseInput(
		[]dc.AcceptanceCriterion{{ID: "AC-1", Description: "logout", Method: dc.VerifyUnitTest, Required: true, TestSelectors: []string{"TestLogout"}}},
		checks, passingOutcomes,
	))
	if res := verify.ToMCP("TASK-BIND", gaps, meta); res.Passed || res.Status != "blocked" {
		t.Fatalf("mismatched selector should block: %+v", res)
	}

	// 3. Matching test_selector + matching static_check check_id verifies cleanly with NO coarse_acceptance_proof.
	gaps, meta = verify.Run(context.Background(), baseInput(
		[]dc.AcceptanceCriterion{
			{ID: "AC-1", Description: "token check", Method: dc.VerifyUnitTest, Required: true, TestSelectors: []string{"TestVerifyToken"}},
			{ID: "AC-2", Description: "vet clean", Method: dc.VerifyStaticCheck, Required: true, CheckIDs: []string{"lint-vet"}},
		},
		checks, passingOutcomes,
	))
	res := verify.ToMCP("TASK-BIND", gaps, meta)
	if !res.Passed || res.Status != "verified" {
		t.Fatalf("bound criteria with matching evidence should verify: status=%s gaps=%+v", res.Status, gaps)
	}
	if len(gapsOfType(gaps, "coarse_acceptance_proof")) != 0 {
		t.Fatalf("coarse_acceptance_proof must never be emitted, got %+v", gaps)
	}
}

func TestNonEmptyCodeDiffRequiresCriteriaOrVerificationCheck(t *testing.T) {
	// Code diff with neither acceptance criteria nor verification checks must block (even in advisory mode).
	for _, mode := range []string{"enforce", "advisory"} {
		in := verify.Input{
			Task: &store.Task{
				ID:           "TASK-NOCOV",
				PlannedFiles: []dc.PlannedFile{{Path: "src/app.go", AllowedChange: dc.ChangeModify}},
			},
			GateMode:     mode,
			AllowNoRigor: true,
			ChangedFiles: []string{"src/app.go"},
			DiffContent:  "diff --git a/src/app.go b/src/app.go\n+func x() {}\n",
			WorkPresent:  true,
		}
		gaps, meta := verify.Run(context.Background(), in)
		res := verify.ToMCP("TASK-NOCOV", gaps, meta)
		if res.Passed || res.Status != "blocked" {
			t.Fatalf("mode=%s: code diff without criteria or checks must block, got status=%s gaps=%+v", mode, res.Status, gaps)
		}
	}

	// Pure documentation diff (README.md) is not blocked for omitting code verification checks.
	docIn := verify.Input{
		Task: &store.Task{
			ID:           "TASK-DOC",
			PlannedFiles: []dc.PlannedFile{{Path: "README.md", AllowedChange: dc.ChangeModify}},
		},
		GateMode:     "enforce",
		AllowNoRigor: true,
		ChangedFiles: []string{"README.md"},
		DiffContent:  "diff --git a/README.md b/README.md\n+# Docs\n",
		WorkPresent:  true,
	}
	gaps, meta := verify.Run(context.Background(), docIn)
	if res := verify.ToMCP("TASK-DOC", gaps, meta); !res.Passed || res.Status != "verified" {
		t.Fatalf("pure doc diff should not be blocked: status=%s gaps=%+v", res.Status, gaps)
	}
}

func TestMultiLanguageASTAndUnknownExtensionDegrade(t *testing.T) {
	root := t.TempDir()
	// Unknown code extension (.zig) with no stub triggers degraded status via dcverify.
	zigSrc := "pub fn add(a: i32, b: i32) i32 { return a + b; }\n"
	if err := os.WriteFile(filepath.Join(root, "math.zig"), []byte(zigSrc), 0o600); err != nil {
		t.Fatal(err)
	}
	diff := "diff --git a/math.zig b/math.zig\nnew file mode 100644\n--- /dev/null\n+++ b/math.zig\n@@ -0,0 +1 @@\n+" + zigSrc
	in := verify.Input{
		Root: root,
		Task: &store.Task{
			ID:           "TASK-ZIG",
			PlannedFiles: []dc.PlannedFile{{Path: "math.zig", AllowedChange: dc.ChangeCreate}},
		},
		GateMode:           "enforce",
		ChangedFiles:       []string{"math.zig"},
		DiffContent:        diff,
		WorkPresent:        true,
		Rigor:              dcverify.New(testsupport.DCVerify(t), root),
		VerificationChecks: []dc.RunnerDescriptor{{ID: "zig-check", Runner: "true"}},
		RunDescriptor:      func(dc.RunnerDescriptor) verify.CommandOutcome { return verify.CommandOutcome{ExitCode: 0} },
	}
	gaps, meta := verify.Run(context.Background(), in)
	res := verify.ToMCP("TASK-ZIG", gaps, meta)
	if res.Passed || res.Status != "degraded" {
		t.Fatalf("unknown code extension .zig should degrade, got status=%s passed=%v gaps=%+v reasons=%v", res.Status, res.Passed, gaps, res.DegradedReasons)
	}
	if !strings.Contains(strings.Join(res.DegradedReasons, " "), "math.zig") {
		t.Fatalf("degraded reasons should name math.zig, got %v", res.DegradedReasons)
	}
}

func TestSignedStubWaiverStoreRoundTripAndVerification(t *testing.T) {
	ctx := context.Background()
	root := t.TempDir()
	client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
	t.Cleanup(client.Close)

	// Install trusted signer public key in .devcouncil/review_signers.json.
	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	line, err := dc.PublicSignerLine("waiver-signer-1", priv)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".devcouncil", "review_signers.json"), []byte(`{"signers":[`+line+`]}`), 0o600); err != nil {
		t.Fatal(err)
	}

	// Create a file with a blocking stub AND an inline allow-stub comment.
	srcDir := filepath.Join(root, "src")
	if err := os.MkdirAll(srcDir, 0o755); err != nil {
		t.Fatal(err)
	}
	code := "// allow-stub: author trying to bypass\npub fn pending() { todo!() }\n"
	if err := os.WriteFile(filepath.Join(srcDir, "lib.rs"), []byte(code), 0o600); err != nil {
		t.Fatal(err)
	}
	diff := "diff --git a/src/lib.rs b/src/lib.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/lib.rs\n@@ -0,0 +1,2 @@\n+// allow-stub: author trying to bypass\n+pub fn pending() { todo!() }\n"

	makeInput := func(ev verify.StubWaiverEvidence) verify.Input {
		return verify.Input{
			Root: root,
			Task: &store.Task{
				ID:           "TASK-WAIVER",
				PlannedFiles: []dc.PlannedFile{{Path: "src/lib.rs", AllowedChange: dc.ChangeCreate}},
			},
			GateMode:           "enforce",
			ChangedFiles:       []string{"src/lib.rs"},
			DiffContent:        diff,
			WorkPresent:        true,
			Rigor:              dcverify.New(testsupport.DCVerify(t), root),
			StubWaivers:        ev,
			VerificationChecks: []dc.RunnerDescriptor{{ID: "check-1", Runner: "true"}},
			RunDescriptor:      func(dc.RunnerDescriptor) verify.CommandOutcome { return verify.CommandOutcome{ExitCode: 0} },
		}
	}

	// 1. Untrusted signer waiver stored in dcstore must NOT downgrade the stub.
	_, roguePriv, _ := ed25519.GenerateKey(rand.Reader)
	rogueWaiver := dc.StubWaiver{
		Schema: dc.StubWaiverSchema,
		TaskID: "TASK-WAIVER",
		Path:   "src/lib.rs",
		Line:   2,
		Reason: "rogue key attempt",
	}
	if err := rogueWaiver.Sign("waiver-signer-1", roguePriv); err != nil {
		t.Fatal(err)
	}
	if _, err := client.StubWaiverAppend(ctx, rogueWaiver); err != nil {
		t.Fatal(err)
	}
	ev := verify.LoadStubWaiverEvidence(ctx, root, client, "TASK-WAIVER")
	gaps, meta := verify.Run(ctx, makeInput(ev))
	if res := verify.ToMCP("TASK-WAIVER", gaps, meta); res.Passed || res.Status != "blocked" {
		t.Fatalf("rogue-signed waiver must NOT pass verification: %+v", res)
	}

	// 2. Expired waiver signed by trusted key must NOT downgrade the stub.
	expiredWaiver := dc.StubWaiver{
		Schema:    dc.StubWaiverSchema,
		TaskID:    "TASK-WAIVER",
		Path:      "src/lib.rs",
		Line:      2,
		Reason:    "expired waiver",
		ExpiresAt: time.Now().UTC().Add(-time.Hour).Format(time.RFC3339),
	}
	if err := expiredWaiver.Sign("waiver-signer-1", priv); err != nil {
		t.Fatal(err)
	}
	if _, err := client.StubWaiverAppend(ctx, expiredWaiver); err != nil {
		t.Fatal(err)
	}
	ev = verify.LoadStubWaiverEvidence(ctx, root, client, "TASK-WAIVER")
	gaps, meta = verify.Run(ctx, makeInput(ev))
	if res := verify.ToMCP("TASK-WAIVER", gaps, meta); res.Passed || res.Status != "blocked" {
		t.Fatalf("expired waiver must NOT pass verification: %+v", res)
	}

	// 3. Valid, non-expired, trusted-key waiver downgrades stub_detected -> advisory stub_declared.
	validWaiver := dc.StubWaiver{
		Schema:    dc.StubWaiverSchema,
		TaskID:    "TASK-WAIVER",
		Path:      "src/lib.rs",
		Line:      2,
		Reason:    "approved staged rollout in follow-up task",
		ExpiresAt: time.Now().UTC().Add(24 * time.Hour).Format(time.RFC3339),
	}
	if err := validWaiver.Sign("waiver-signer-1", priv); err != nil {
		t.Fatal(err)
	}
	if _, err := client.StubWaiverAppend(ctx, validWaiver); err != nil {
		t.Fatal(err)
	}
	ev = verify.LoadStubWaiverEvidence(ctx, root, client, "TASK-WAIVER")
	gaps, meta = verify.Run(ctx, makeInput(ev))
	res := verify.ToMCP("TASK-WAIVER", gaps, meta)
	if !res.Passed || res.Status != "verified" {
		t.Fatalf("valid signed waiver should downgrade blocking stub to advisory: status=%s gaps=%+v", res.Status, gaps)
	}
	declared := gapsOfType(gaps, "stub_declared")
	if len(declared) != 1 || declared[0].Blocking {
		t.Fatalf("expected 1 non-blocking stub_declared gap, got %+v", declared)
	}
}
