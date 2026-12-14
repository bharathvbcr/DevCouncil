package prreview

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/llm/bedrock"
)

// fakeAWSKeyID is an obviously fake access key id built at run time so the
// literal never appears in the source.
var fakeAWSKeyID = "AKIA" + "IOSFODNN7EXAMPLE"

func secretDiff() string {
	return "diff --git a/cfg/aws.go b/cfg/aws.go\n--- a/cfg/aws.go\n+++ b/cfg/aws.go\n@@ -1,1 +1,2 @@\n package cfg\n+const keyID = \"" + fakeAWSKeyID + "\"\n"
}

func TestRunnerScrubsPromptBeforeProviderCall(t *testing.T) {
	mock := newMockBedrockServer(t, nil)
	runner, err := NewRunner(Config{
		Bedrock:          mock.bedrockConfig(bedrock.ServiceTierFlex),
		BudgetLedgerPath: filepath.Join(t.TempDir(), "budget.json"),
		BudgetCapNanoUSD: 5_000_000_000,
		Scrubber:         &redact.Scrubber{},
	})
	if err != nil {
		t.Fatalf("NewRunner: %v", err)
	}
	if _, err := runner.Run(context.Background(), ReviewRequest{
		TaskID:      "pr-scrub",
		SubjectHash: "git-head:2222222222222222222222222222222222222222",
		Diff:        secretDiff(),
	}); err != nil {
		t.Fatalf("Run: %v", err)
	}
	if mock.calls.Load() != 2 {
		t.Fatalf("expected 2 provider calls, got %d", mock.calls.Load())
	}
	for i, body := range mock.bodies {
		if strings.Contains(body, fakeAWSKeyID) {
			t.Fatalf("provider call %d received the unscrubbed secret", i)
		}
		if !strings.Contains(body, "keyID") {
			t.Fatalf("provider call %d lost the changed line entirely: %s", i, body)
		}
	}
}

func TestRunnerFailingScrubberMakesNoProviderCall(t *testing.T) {
	mock := newMockBedrockServer(t, nil)
	runner, err := NewRunner(Config{
		Bedrock:          mock.bedrockConfig(bedrock.ServiceTierFlex),
		BudgetLedgerPath: filepath.Join(t.TempDir(), "budget.json"),
		BudgetCapNanoUSD: 5_000_000_000,
		// RequireBinary without a client fails every Scrub call.
		Scrubber: &redact.Scrubber{RequireBinary: true},
	})
	if err != nil {
		t.Fatalf("NewRunner: %v", err)
	}
	_, err = runner.Run(context.Background(), ReviewRequest{
		TaskID:      "pr-scrub-fail",
		SubjectHash: "git-head:2222222222222222222222222222222222222222",
		Diff:        secretDiff(),
	})
	if err == nil {
		t.Fatal("expected Run to fail when the prompt cannot be scrubbed")
	}
	if mock.calls.Load() != 0 {
		t.Fatalf("expected 0 provider calls after a scrub failure, got %d", mock.calls.Load())
	}
}

func TestAutoFixScrubsPromptBeforeProviderCall(t *testing.T) {
	newCfg := func(mock *mockBedrockServer, dir string, s *redact.Scrubber) AutoFixConfig {
		return AutoFixConfig{
			Enabled:          true,
			MaxIterations:    1,
			Bedrock:          mock.bedrockConfig(bedrock.ServiceTierFlex),
			BudgetLedgerPath: filepath.Join(dir, "budget.json"),
			BudgetCapNanoUSD: 5_000_000_000,
			Scrubber:         s,
			VerifyRigor:      func(context.Context, string) (bool, string, error) { return false, "rejected", nil },
			VerifyBlast:      func(context.Context, string) (*devmap.Blast, error) { return nil, nil },
		}
	}
	req := func(dir string) AutoFixRequest {
		return AutoFixRequest{
			TaskID:   "pr-autofix-scrub",
			RepoDir:  dir,
			Findings: []dc.ReviewFinding{{ID: "PR-1", Severity: dc.SeverityMajor, Summary: "hard-coded key", Location: "cfg/aws.go:2", Resolution: dc.ResolutionOpen}},
			Context:  SliceContext(secretDiff(), nil, SliceOptions{}),
		}
	}

	dir := t.TempDir()
	mock := newMockBedrockServer(t, nil)
	if _, err := RunAutoFixLoop(context.Background(), newCfg(mock, dir, &redact.Scrubber{}), req(dir)); err != nil {
		t.Fatalf("RunAutoFixLoop: %v", err)
	}
	if mock.calls.Load() != 1 {
		t.Fatalf("expected 1 provider call, got %d", mock.calls.Load())
	}
	if strings.Contains(mock.bodies[0], fakeAWSKeyID) {
		t.Fatal("auto-fix provider call received the unscrubbed secret")
	}

	dir = t.TempDir()
	failing := newMockBedrockServer(t, nil)
	if _, err := RunAutoFixLoop(context.Background(), newCfg(failing, dir, &redact.Scrubber{RequireBinary: true}), req(dir)); err == nil {
		t.Fatal("expected auto-fix to fail when its prompt cannot be scrubbed")
	}
	if failing.calls.Load() != 0 {
		t.Fatalf("expected 0 provider calls after a scrub failure, got %d", failing.calls.Load())
	}
}

func TestRunnerRequiresExplicitFindingsArray(t *testing.T) {
	for _, reply := range []string{`{}`, `null`, `{"findings":null}`, `{"verdict":"ok"}`} {
		mock := newMockBedrockServer(t, []string{reply, reply})
		runner, err := NewRunner(Config{
			Bedrock:          mock.bedrockConfig(bedrock.ServiceTierFlex),
			BudgetLedgerPath: filepath.Join(t.TempDir(), "budget.json"),
			BudgetCapNanoUSD: 5_000_000_000,
		})
		if err != nil {
			t.Fatalf("NewRunner: %v", err)
		}
		_, err = runner.Run(context.Background(), ReviewRequest{
			TaskID:      "pr-empty-reply",
			SubjectHash: "git-head:2222222222222222222222222222222222222222",
			Diff:        "diff --git a/a.go b/a.go\n+++ b/a.go\n@@ -1,1 +1,2 @@\n+x := 1\n",
		})
		if err == nil || !strings.Contains(err.Error(), "only 0/2 independent reviewers completed") {
			t.Fatalf("reply %s: expected no completed reviewers, got err=%v", reply, err)
		}
	}

	mock := newMockBedrockServer(t, []string{`{"findings":[]}`, `{"findings":[]}`})
	runner, err := NewRunner(Config{
		Bedrock:          mock.bedrockConfig(bedrock.ServiceTierFlex),
		BudgetLedgerPath: filepath.Join(t.TempDir(), "budget.json"),
		BudgetCapNanoUSD: 5_000_000_000,
	})
	if err != nil {
		t.Fatalf("NewRunner: %v", err)
	}
	if _, err := runner.Run(context.Background(), ReviewRequest{
		TaskID:      "pr-clean-reply",
		SubjectHash: "git-head:2222222222222222222222222222222222222222",
		Diff:        "diff --git a/a.go b/a.go\n+++ b/a.go\n@@ -1,1 +1,2 @@\n+x := 1\n",
	}); err != nil {
		t.Fatalf("explicit empty findings array must count as a completed review: %v", err)
	}
}

func TestSliceContextKeepsDirectivesAndAttributes(t *testing.T) {
	diff := "diff --git a/pkg/os.go b/pkg/os.go\n--- a/pkg/os.go\n+++ b/pkg/os.go\n@@ -1,1 +1,3 @@\n+//go:build linux\n+//go:linkname now runtime.nanotime\n package pkg\n" +
		"diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,1 +1,2 @@\n+#[cfg(test)]\n mod tests;\n" +
		"diff --git a/c/a.c b/c/a.c\n--- a/c/a.c\n+++ b/c/a.c\n@@ -1,1 +1,2 @@\n+#include <stdlib.h>\n int x;\n"
	sliced := SliceContext(diff, nil, SliceOptions{})
	for _, want := range []string{"+//go:build linux", "+//go:linkname now runtime.nanotime", "+#[cfg(test)]", "+#include <stdlib.h>"} {
		if !strings.Contains(sliced.PromptText, want+"\n") {
			t.Fatalf("expected %q verbatim in reviewer input, got:\n%s", want, sliced.PromptText)
		}
	}
}

func TestSliceContextReservesBudgetForChangedHunks(t *testing.T) {
	blast := &devmap.Blast{}
	for i := 0; i < 5000; i++ {
		blast.Impacted = append(blast.Impacted, devmap.BlastImpact{Distance: 1, FilePath: fmt.Sprintf("pkg/caller%d.go", i), QualifiedName: fmt.Sprintf("pkg.Caller%d", i)})
	}
	diff := "diff --git a/a.go b/a.go\n--- a/a.go\n+++ b/a.go\n@@ -1,1 +1,2 @@\n package a\n+var changedLine = 1\n"
	sliced := SliceContext(diff, blast, SliceOptions{})
	if !strings.Contains(sliced.PromptText, "+var changedLine = 1") {
		t.Fatalf("changed hunk was pushed out of the prompt by metadata (len=%d)", len(sliced.PromptText))
	}
	if len(sliced.PromptText) > DefaultMaxSliceBytes {
		t.Fatalf("prompt exceeds cap: %d > %d", len(sliced.PromptText), DefaultMaxSliceBytes)
	}
	if !sliced.Truncated || sliced.OmittedHunks != 0 || !strings.Contains(sliced.PromptText, "[truncated:") {
		t.Fatalf("expected truncated metadata with a marker and no omitted hunks, got truncated=%v omitted=%d", sliced.Truncated, sliced.OmittedHunks)
	}
}

func TestSliceContextMarksOmittedHunks(t *testing.T) {
	var diff strings.Builder
	for i := 0; i < 40; i++ {
		fmt.Fprintf(&diff, "diff --git a/f%d.go b/f%d.go\n--- a/f%d.go\n+++ b/f%d.go\n@@ -1,1 +1,2 @@\n+%s\n", i, i, i, i, strings.Repeat("é", 60))
	}
	sliced := SliceContext(diff.String(), nil, SliceOptions{MaxBytes: 2000})
	if len(sliced.PromptText) > 2000 {
		t.Fatalf("prompt exceeds cap: %d", len(sliced.PromptText))
	}
	if !utf8.ValidString(sliced.PromptText) {
		t.Fatal("truncation split a UTF-8 rune")
	}
	if !sliced.Truncated || sliced.OmittedHunks == 0 || sliced.OmittedHunks >= 40 {
		t.Fatalf("expected some but not all hunks omitted, got truncated=%v omitted=%d", sliced.Truncated, sliced.OmittedHunks)
	}
	if !strings.Contains(sliced.PromptText, fmt.Sprintf("[truncated: %d of 40 changed hunks omitted", sliced.OmittedHunks)) {
		t.Fatalf("expected an omitted-hunks marker, got:\n%s", sliced.PromptText)
	}
}

func TestRunnerFlagsRecordWhenHunksAreOmitted(t *testing.T) {
	var diff strings.Builder
	for i := 0; i < 40; i++ {
		fmt.Fprintf(&diff, "diff --git a/f%d.go b/f%d.go\n--- a/f%d.go\n+++ b/f%d.go\n@@ -1,1 +1,2 @@\n+var v%d = %q\n", i, i, i, i, i, strings.Repeat("x", 60))
	}
	mock := newMockBedrockServer(t, nil)
	runner, err := NewRunner(Config{
		Bedrock:          mock.bedrockConfig(bedrock.ServiceTierFlex),
		BudgetLedgerPath: filepath.Join(t.TempDir(), "budget.json"),
		BudgetCapNanoUSD: 5_000_000_000,
	})
	if err != nil {
		t.Fatalf("NewRunner: %v", err)
	}
	res, err := runner.Run(context.Background(), ReviewRequest{
		TaskID:       "pr-omitted",
		SubjectHash:  "git-head:2222222222222222222222222222222222222222",
		Diff:         diff.String(),
		SliceOptions: SliceOptions{MaxBytes: 2000},
	})
	if err != nil {
		t.Fatalf("Run: %v", err)
	}
	if res.Sliced.OmittedHunks == 0 {
		t.Fatal("expected omitted hunks")
	}
	if !strings.Contains(res.Record.Isolation.Detail, fmt.Sprintf("omitted or cut %d of 40 changed hunks", res.Sliced.OmittedHunks)) {
		t.Fatalf("signed record does not flag omitted hunks: %q", res.Record.Isolation.Detail)
	}
}

func TestAutoFixLoopRestoresRejectedAttemptsAndReturnsPatchAgainstOriginal(t *testing.T) {
	const original = "package app\nfunc Check() bool { return true }\nfunc Other() int { return 1 }\n"
	mkRepo := func(t *testing.T) string {
		dir := t.TempDir()
		if err := os.WriteFile(filepath.Join(dir, "app.go"), []byte(original), 0o644); err != nil {
			t.Fatal(err)
		}
		return dir
	}
	marshal := func(p AutoFixPatch) string { b, _ := json.Marshal(p); return string(b) }
	findings := []dc.ReviewFinding{{ID: "PR-1", Severity: dc.SeverityBlocker, Summary: "fail closed", Location: "app.go:2", Resolution: dc.ResolutionOpen}}
	rigor := func(_ context.Context, repoDir string) (bool, string, error) {
		data, _ := os.ReadFile(filepath.Join(repoDir, "app.go"))
		if strings.Contains(string(data), "TODO") || strings.Contains(string(data), "return 2") {
			return false, "rejected", nil
		}
		return true, "", nil
	}
	blastOK := func(context.Context, string) (*devmap.Blast, error) { return &devmap.Blast{Complete: true}, nil }

	// Attempt 1 is rejected by dcverify; attempt 2 partially applies (its
	// second edit misses); attempt 3 is written against the original tree.
	dir := mkRepo(t)
	final := AutoFixPatch{CommitMessage: "fix", Edits: []FileEdit{{Path: "app.go", OldText: "return true", NewText: "return false"}}}
	mock := newMockBedrockServer(t, []string{
		marshal(AutoFixPatch{Edits: []FileEdit{{Path: "app.go", OldText: "return true", NewText: "return false // TODO"}}}),
		marshal(AutoFixPatch{Edits: []FileEdit{{Path: "app.go", OldText: "return 1", NewText: "return 2"}, {Path: "app.go", OldText: "absent", NewText: "x"}}}),
		marshal(final),
	})
	res, err := RunAutoFixLoop(context.Background(), AutoFixConfig{
		Enabled: true, MaxIterations: 3,
		Bedrock:          mock.bedrockConfig(bedrock.ServiceTierFlex),
		BudgetLedgerPath: filepath.Join(t.TempDir(), "budget.json"),
		BudgetCapNanoUSD: 5_000_000_000,
		VerifyRigor:      rigor, VerifyBlast: blastOK,
	}, AutoFixRequest{TaskID: "pr-autofix-restore", RepoDir: dir, Findings: findings})
	if err != nil {
		t.Fatalf("RunAutoFixLoop: %v", err)
	}
	if !res.Verified || res.Iterations != 3 {
		t.Fatalf("expected a verified result on attempt 3, got %+v", res)
	}
	verified, _ := os.ReadFile(filepath.Join(dir, "app.go"))
	fresh := mkRepo(t)
	if err := defaultApplyPatch(context.Background(), fresh, res.Patch); err != nil {
		t.Fatalf("returned patch does not apply to the original checkout: %v", err)
	}
	reproduced, _ := os.ReadFile(filepath.Join(fresh, "app.go"))
	if string(reproduced) != string(verified) {
		t.Fatalf("returned patch does not reproduce the verified tree:\nverified:   %q\nreproduced: %q", verified, reproduced)
	}

	// An exhausted loop leaves the checkout as it found it.
	dir = mkRepo(t)
	rejected := newMockBedrockServer(t, []string{
		marshal(AutoFixPatch{Edits: []FileEdit{{Path: "app.go", OldText: "return true", NewText: "return false // TODO"}}}),
		marshal(AutoFixPatch{Edits: []FileEdit{{Path: "app.go", OldText: "return 1", NewText: "return 2"}}}),
	})
	res, err = RunAutoFixLoop(context.Background(), AutoFixConfig{
		Enabled: true, MaxIterations: 2,
		Bedrock:          rejected.bedrockConfig(bedrock.ServiceTierFlex),
		BudgetLedgerPath: filepath.Join(t.TempDir(), "budget.json"),
		BudgetCapNanoUSD: 5_000_000_000,
		VerifyRigor:      rigor, VerifyBlast: blastOK,
	}, AutoFixRequest{TaskID: "pr-autofix-exhausted", RepoDir: dir, Findings: findings})
	if err != nil {
		t.Fatalf("RunAutoFixLoop: %v", err)
	}
	if res.Verified {
		t.Fatalf("expected no verified result, got %+v", res)
	}
	after, _ := os.ReadFile(filepath.Join(dir, "app.go"))
	if string(after) != original {
		t.Fatalf("exhausted loop left unverified edits in the checkout: %q", after)
	}
}
