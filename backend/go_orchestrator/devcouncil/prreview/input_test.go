package prreview

import (
	"context"
	"path/filepath"
	"strings"
	"testing"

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
