package prgateapp

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestRunManviReviewRequiresConfigAndConsent(t *testing.T) {
	r := &CLIRunner{}
	req := RunRequest{
		Owner:   "acme",
		Repo:    "demo",
		BaseSHA: strings.Repeat("a", 40),
		HeadSHA: strings.Repeat("b", 40),
	}
	if _, err := r.RunManviReview(context.Background(), req, ManviReviewOptions{AllowEgress: true}); err == nil {
		t.Fatal("expected error when ManviBin is empty")
	}
	r.ManviBin = "/usr/local/bin/manvi"
	if _, err := r.RunManviReview(context.Background(), req, ManviReviewOptions{AllowEgress: false}); err == nil {
		t.Fatal("expected error when AllowEgress is false")
	}
}

func TestRunManviReviewRejectsBinaryInsideCheckout(t *testing.T) {
	workDir := t.TempDir()
	repoDir := filepath.Join(workDir, "repo")
	if err := os.MkdirAll(repoDir, 0o700); err != nil {
		t.Fatal(err)
	}
	insideBin := filepath.Join(repoDir, "manvi")
	if err := os.WriteFile(insideBin, []byte("#!/bin/sh\nexit 0\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	r := &CLIRunner{ManviBin: insideBin}
	checkout := &ephemeralCheckout{workDir: workDir, repoDir: repoDir}
	_, err := r.runManviReviewInCheckout(context.Background(), checkout, RunRequest{
		BaseSHA: strings.Repeat("a", 40),
		HeadSHA: strings.Repeat("b", 40),
	}, ManviReviewOptions{AllowEgress: true})
	if err == nil || !strings.Contains(err.Error(), "inside untrusted repository checkout") {
		t.Fatalf("expected untrusted checkout refusal, got %v", err)
	}
}

func TestRunManviReviewInvokesExternalManviWithStrippedSecrets(t *testing.T) {
	workDir := t.TempDir()
	repoDir := filepath.Join(workDir, "repo")
	binDir := t.TempDir()
	if err := os.MkdirAll(repoDir, 0o700); err != nil {
		t.Fatal(err)
	}
	envDump := filepath.Join(t.TempDir(), "child.env")
	argsDump := filepath.Join(t.TempDir(), "child.args")
	fakeManvi := filepath.Join(binDir, "manvi")
	script := `#!/bin/sh
env > "` + envDump + `"
printf '%s\n' "$@" > "` + argsDump + `"
cat <<'EOF'
{
  "ok": true,
  "summary": "Review completed cleanly.",
  "verdict": {"recommendation": "changes_required", "decided_by": ["1 blocker finding"]},
  "session_ids": ["sess-1", "sess-2"],
  "lease_id": "lease-99",
  "store_review_id": 7,
  "review_record": {"schema": 1, "signature": "sig-abc"}
}
EOF
exit 10
`
	if err := os.WriteFile(fakeManvi, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}

	r := &CLIRunner{
		ManviBin:    fakeManvi,
		DevMapBin:   filepath.Join(binDir, "devmap"),
		DCVerifyBin: filepath.Join(binDir, "dcverify"),
		DCGrepBin:   filepath.Join(binDir, "dcgrep"),
	}
	checkout := &ephemeralCheckout{
		workDir: workDir,
		repoDir: repoDir,
		baseEnv: []string{
			"PATH=" + os.Getenv("PATH"),
			"GITHUB_TOKEN=secret-gh-token",
			"DEVCOUNCIL_WEBHOOK_SECRET=secret-wh",
		},
	}

	res, err := r.runManviReviewInCheckout(context.Background(), checkout, RunRequest{
		Owner:      "acme",
		Repo:       "demo",
		PullNumber: 12,
		BaseSHA:    strings.Repeat("a", 40),
		HeadSHA:    strings.Repeat("b", 40),
	}, ManviReviewOptions{
		AllowEgress:      true,
		RunAffectedTests: true,
		RequiredChecks:   []string{"vet=go vet ./..."},
		ExtraEnv: []string{
			"GH_TOKEN=should-be-stripped",
			"MANVI_PR_REVIEW_PROVIDER=bedrock",
		},
	})
	if err != nil {
		t.Fatalf("runManviReviewInCheckout returned error: %v", err)
	}
	if res.ExitCode != 10 {
		t.Fatalf("exit_code = %d, want 10", res.ExitCode)
	}
	if res.Verdict == nil || res.Verdict.Recommendation != "changes_required" {
		t.Fatalf("verdict = %+v, want changes_required", res.Verdict)
	}
	if len(res.SessionIDs) != 2 || res.LeaseID != "lease-99" || res.StoreReviewID != 7 {
		t.Fatalf("unexpected review metadata: %+v", res)
	}
	if res.ReviewRecord.Signature != "sig-abc" {
		t.Fatalf("review_record.signature = %q, want sig-abc", res.ReviewRecord.Signature)
	}

	envBytes, err := os.ReadFile(envDump)
	if err != nil {
		t.Fatal(err)
	}
	envText := string(envBytes)
	for _, forbidden := range []string{"GITHUB_TOKEN=", "GH_TOKEN=", "DEVCOUNCIL_WEBHOOK_SECRET="} {
		if strings.Contains(envText, forbidden) {
			t.Fatalf("child env leaked forbidden secret %q:\n%s", forbidden, envText)
		}
	}
	for _, required := range []string{
		"MANVI_PR_REVIEW_ALLOW_EGRESS=1",
		"MANVI_PR_REVIEW_PROVIDER=bedrock",
		"MANVI_GREP_BINARY=" + filepath.Join(binDir, "dcgrep"),
	} {
		if !strings.Contains(envText, required) {
			t.Fatalf("child env missing %q:\n%s", required, envText)
		}
	}

	argsBytes, err := os.ReadFile(argsDump)
	if err != nil {
		t.Fatal(err)
	}
	argsText := string(argsBytes)
	for _, wantArg := range []string{"review", "--checkout", "--allow-egress", "--json", "--affected-tests", "--required-check", "vet=go vet ./..."} {
		if !strings.Contains(argsText, wantArg) {
			t.Fatalf("child args missing %q:\n%s", wantArg, argsText)
		}
	}
}
