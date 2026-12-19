package prgateapp

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func countMarkerLines(t *testing.T, path string) int {
	t.Helper()
	b, err := os.ReadFile(path)
	if os.IsNotExist(err) {
		return 0
	}
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	trimmed := strings.TrimSpace(string(b))
	if trimmed == "" {
		return 0
	}
	return len(strings.Split(trimmed, "\n"))
}

func TestCLIRunnerShortCircuitsOnStage1BlockingCollisions(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}

	t.Run("duplicate_patch_skips_verify_and_both_devmap_builds", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		baseSHA := fx.commitFile("pkg/foo.go", "package pkg\n\nfunc Foo() int { return 1 }\n", "base")

		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-target", baseSHA)
		headSHA := fx.commitFile("pkg/foo.go", "package pkg\n\nfunc Foo() int { return 2 }\n", "target change")

		// Sibling PR with identical diff (same canonical git patch-id).
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-sib-dup", baseSHA)
		sibSHA := fx.commitFile("pkg/foo.go", "package pkg\n\nfunc Foo() int { return 2 }\n", "duplicate change")
		fx.pushAll()

		dcverifyCounter := filepath.Join(t.TempDir(), "dcverify.count")
		devmapCounter := filepath.Join(t.TempDir(), "devmap.count")

		runner := &CLIRunner{
			DCVerifyBin: writeFakeDCVerify(t, dcverifyCounter),
			DevMapBin:   writeFakeDevMap(t, devmapCounter),
			BuildIndex:  true,
			Timeout:     30 * time.Second,
		}

		res, err := runner.RunSuite(context.Background(), RunRequest{
			Owner:      "acme",
			Repo:       "widget",
			CloneURL:   fx.cloneURL,
			BaseRef:    "main",
			BaseSHA:    baseSHA,
			HeadSHA:    headSHA,
			PullNumber: 101,
			EventType:  "pull_request",
			Siblings: []SiblingPR{
				{Number: 100, BaseSHA: baseSHA, HeadSHA: sibSHA, OverlappingPaths: []string{"pkg/foo.go"}},
			},
		})
		if err != nil {
			t.Fatalf("RunSuite returned unexpected error: %v", err)
		}
		if !res.ShortCircuitedByDedup {
			t.Fatalf("expected ShortCircuitedByDedup=true")
		}
		if !res.Dedup.HasBlockingCollision() {
			t.Fatalf("expected Dedup.HasBlockingCollision()=true")
		}
		if res.Dedup.MergeQueuePlan != nil {
			t.Fatalf("expected Stage 4 MergeQueuePlan to be skipped (nil), got %+v", res.Dedup.MergeQueuePlan)
		}
		if res.PRGate.Outcome != prgate.OutcomeFailure || res.PRGate.ExitCode != prgate.ExitFail {
			t.Fatalf("expected fail-closed PRGate outcome=failure exit=1, got outcome=%q exit=%d", res.PRGate.Outcome, res.PRGate.ExitCode)
		}
		if res.Verify.Passed || res.Verify.Verdict != VerifyVerdictFailed {
			t.Fatalf("expected fail-closed Verify verdict=failed passed=false, got verdict=%q passed=%v", res.Verify.Verdict, res.Verify.Passed)
		}
		if got := countMarkerLines(t, dcverifyCounter); got != 0 {
			t.Fatalf("dcverify invocations = %d, want 0 on Stage 1 short-circuit", got)
		}
		if got := countMarkerLines(t, devmapCounter); got != 0 {
			t.Fatalf("devmap invocations = %d, want 0 (skipping both HeadSHA and Stage 4 base-worktree builds)", got)
		}
	})

	t.Run("merge_conflict_skips_verify_and_both_devmap_builds", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		baseSHA := fx.commitFile("pkg/bar.go", "package pkg\n\nfunc Bar() int { return 1 }\n", "base")

		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-target", baseSHA)
		headSHA := fx.commitFile("pkg/bar.go", "package pkg\n\nfunc Bar() int { return 42 }\n", "target edit")

		// Sibling PR modifies the same line differently -> 3-way merge-tree conflict.
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-sib-conflict", baseSHA)
		sibSHA := fx.commitFile("pkg/bar.go", "package pkg\n\nfunc Bar() int { return 99 }\n", "conflicting edit")
		fx.pushAll()

		dcverifyCounter := filepath.Join(t.TempDir(), "dcverify.count")
		devmapCounter := filepath.Join(t.TempDir(), "devmap.count")

		runner := &CLIRunner{
			DCVerifyBin: writeFakeDCVerify(t, dcverifyCounter),
			DevMapBin:   writeFakeDevMap(t, devmapCounter),
			BuildIndex:  true,
			Timeout:     30 * time.Second,
		}

		res, err := runner.RunSuite(context.Background(), RunRequest{
			Owner:      "acme",
			Repo:       "widget",
			CloneURL:   fx.cloneURL,
			BaseRef:    "main",
			BaseSHA:    baseSHA,
			HeadSHA:    headSHA,
			PullNumber: 202,
			EventType:  "pull_request",
			Siblings: []SiblingPR{
				{Number: 201, BaseSHA: baseSHA, HeadSHA: sibSHA, OverlappingPaths: []string{"pkg/bar.go"}},
			},
		})
		if err != nil {
			t.Fatalf("RunSuite returned unexpected error: %v", err)
		}
		if !res.ShortCircuitedByDedup {
			t.Fatalf("expected ShortCircuitedByDedup=true")
		}
		if !res.Dedup.HasBlockingCollision() {
			t.Fatalf("expected Dedup.HasBlockingCollision()=true")
		}
		if res.Dedup.MergeQueuePlan != nil {
			t.Fatalf("expected Stage 4 MergeQueuePlan to be skipped (nil), got %+v", res.Dedup.MergeQueuePlan)
		}
		if got := countMarkerLines(t, dcverifyCounter); got != 0 {
			t.Fatalf("dcverify invocations = %d, want 0 on Stage 1 conflict short-circuit", got)
		}
		if got := countMarkerLines(t, devmapCounter); got != 0 {
			t.Fatalf("devmap invocations = %d, want 0 on Stage 1 conflict short-circuit", got)
		}
	})
}

func TestCLIRunnerInProcessRunsDCVerifyOnceWithoutSpawningDevCouncil(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}

	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("pkg/svc.go", "package pkg\n\nfunc Svc() int { return 1 }\n", "base")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", baseSHA)
	headSHA := fx.commitFile("pkg/svc.go", "package pkg\n\nfunc Svc() int { return 2 }\n", "feature")
	fx.pushAll()

	dcverifyCounter := filepath.Join(t.TempDir(), "dcverify.count")
	envDumpPath := filepath.Join(t.TempDir(), "dcverify.env")

	// Set a host secret in the test process env to verify it is stripped from
	// the in-process pipeline's child dcverify subprocess.
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_must_not_leak_to_dcverify")

	dcverifyBin := filepath.Join(t.TempDir(), "dcverify")
	dcverifyScript := fmt.Sprintf(`#!/bin/sh
set -eu
printf '1\n' >> %q
env > %q
cat >/dev/null
cat <<'EOF'
{"ok":true,"schema_version":2,"files":0,"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":true,"in_scope":[],"orphans":[],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"coverage_warnings":[],"substance":{"added_lines":0,"substantive_lines":0,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]},"stub_ast_degraded":[],"binary_scan_degraded":[]}
EOF
`, dcverifyCounter, envDumpPath)
	if err := os.WriteFile(dcverifyBin, []byte(dcverifyScript), 0o755); err != nil {
		t.Fatalf("write dcverify: %v", err)
	}

	devmapCounter := filepath.Join(t.TempDir(), "devmap.count")
	runner := &CLIRunner{
		DevCouncilBin: "", // Explicitly empty: proves no `devcouncil` subprocess is spawned.
		DCVerifyBin:   dcverifyBin,
		DevMapBin:     writeFakeDevMap(t, devmapCounter),
		BuildIndex:    true,
		Timeout:       30 * time.Second,
	}

	res, err := runner.RunSuite(context.Background(), RunRequest{
		Owner:      "acme",
		Repo:       "widget",
		CloneURL:   fx.cloneURL,
		BaseRef:    "main",
		BaseSHA:    baseSHA,
		HeadSHA:    headSHA,
		PullNumber: 55,
		EventType:  "pull_request",
	})
	if err != nil {
		t.Fatalf("RunSuite failed: %v", err)
	}
	if res.ShortCircuitedByDedup {
		t.Fatalf("unexpected ShortCircuitedByDedup=true for clean PR")
	}
	if res.PRGateErr != nil {
		t.Fatalf("unexpected PRGateErr: %v", res.PRGateErr)
	}
	if res.PRGate.Outcome != prgate.OutcomeSuccess {
		t.Fatalf("PRGate.Outcome = %q, want %q (report=%+v)", res.PRGate.Outcome, prgate.OutcomeSuccess, res.PRGate)
	}
	if !res.Verify.Passed || res.Verify.Verdict != VerifyVerdictPassed {
		t.Fatalf("Verify = %+v, want passed", res.Verify)
	}
	if len(res.Verify.ChangedFiles) != 1 || res.Verify.ChangedFiles[0] != "pkg/svc.go" {
		t.Fatalf("Verify.ChangedFiles = %v, want [pkg/svc.go]", res.Verify.ChangedFiles)
	}
	if got := countMarkerLines(t, dcverifyCounter); got != 1 {
		t.Fatalf("dcverify invocations = %d, want exactly 1", got)
	}
	if got := countMarkerLines(t, devmapCounter); got != 2 {
		t.Fatalf("devmap invocations = %d, want 2 (build + prgate-bundle)", got)
	}

	envBytes, err := os.ReadFile(envDumpPath)
	if err != nil {
		t.Fatalf("read env dump: %v", err)
	}
	envText := string(envBytes)
	if !strings.Contains(envText, "GOTOOLCHAIN=local") {
		t.Fatalf("expected GOTOOLCHAIN=local in dcverify child env, got:\n%s", envText)
	}
	if strings.Contains(envText, "DEVCOUNCIL_WEBHOOK_SECRET") {
		t.Fatalf("host secret leaked into dcverify child env")
	}
}

type stubShortCircuitSuiteRunner struct {
	suite SuiteResult
}

func (r *stubShortCircuitSuiteRunner) Run(_ context.Context, _ RunRequest) (prgate.Report, error) {
	return r.suite.PRGate, r.suite.PRGateErr
}

func (r *stubShortCircuitSuiteRunner) RunSuite(_ context.Context, _ RunRequest) (SuiteResult, error) {
	return r.suite, nil
}

type recordingNotifier struct {
	mu      sync.Mutex
	intents []AutoFixIntent
}

func (n *recordingNotifier) NotifyAutoFixIntent(_ context.Context, intent AutoFixIntent) error {
	n.mu.Lock()
	defer n.mu.Unlock()
	n.intents = append(n.intents, intent)
	return nil
}

func signTestWebhook(secret string, body []byte) string {
	mac := hmac.New(sha256.New, []byte(secret))
	_, _ = mac.Write(body)
	return "sha256=" + hex.EncodeToString(mac.Sum(nil))
}

func TestServerProcessJobStage1ShortCircuitFailClosedAndSuppressesAutoFixIntent(t *testing.T) {
	gh := &fakeGitHub{}
	notifier := &recordingNotifier{}
	runner := &stubShortCircuitSuiteRunner{
		suite: SuiteResult{
			ShortCircuitedByDedup: true,
			Dedup: DedupReport{
				BaseRef:           "main",
				BaseSHA:           testBaseSHA,
				HeadSHA:           testHeadSHA,
				InspectedSiblings: 1,
				FetchedSiblings:   1,
				Overlaps: []SiblingOverlap{
					{
						Number:           77,
						HeadSHA:          "3333333333333333333333333333333333333333",
						DuplicatePatch:   true,
						OverlappingPaths: []string{"pkg/foo.go"},
					},
				},
			},
			PRGate: prgate.Report{
				Schema:   prgate.SchemaVersion,
				Outcome:  prgate.OutcomeFailure,
				ExitCode: prgate.ExitFail,
			},
			Verify: VerifyReport{
				BaseSHA: testBaseSHA,
				HeadSHA: testHeadSHA,
				Verdict: VerifyVerdictFailed,
				Passed:  false,
			},
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Runner:        runner,
		Notifier:      notifier,
	})
	defer srv.Shutdown(context.Background())

	payload := makePRPayload(t, false, "public")
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", strings.NewReader(string(payload)))
	req.Header.Set("X-GitHub-Event", "pull_request")
	req.Header.Set("X-GitHub-Delivery", "delivery-short-circuit-1")
	req.Header.Set("X-Hub-Signature-256", signTestWebhook(testSecret, payload))

	rec := httptest.NewRecorder()
	srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusAccepted {
		t.Fatalf("status = %d, want 202", rec.Code)
	}

	waitCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := srv.WaitIdle(waitCtx); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}

	completed := gh.allCompletedCheckRuns()
	for _, name := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
		cr, ok := completed[name]
		if !ok {
			t.Fatalf("missing completed Check Run %q (got keys: %v)", name, completed)
		}
		if cr.Conclusion != "failure" {
			t.Fatalf("Check Run %q conclusion = %q, want failure (fail-closed)", name, cr.Conclusion)
		}
	}
	if strings.Contains(completed[CheckRunName].Output.Summary, AutoFixIntentSchema) {
		t.Fatalf("expected AutoFixIntent to be suppressed from pr-gate Check Run summary on Stage 1 short-circuit")
	}
	if !strings.Contains(completed[CheckRunName].Output.Summary, "#77") {
		t.Fatalf("expected pr-gate short-circuit summary to reference colliding sibling PR #77, got:\n%s", completed[CheckRunName].Output.Summary)
	}
	if !strings.Contains(completed[VerifyCheckRunName].Output.Summary, "#77") {
		t.Fatalf("expected verify short-circuit summary to reference colliding sibling PR #77, got:\n%s", completed[VerifyCheckRunName].Output.Summary)
	}

	notifier.mu.Lock()
	intentCount := len(notifier.intents)
	notifier.mu.Unlock()
	if intentCount != 0 {
		t.Fatalf("expected 0 AutoFixIntent notifications on Stage 1 short-circuit, got %d", intentCount)
	}
}

func TestCLIRunnerWorkerTimeoutTerminatesStalledChildrenCleanly(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("unix process group test")
	}

	cases := []struct {
		name        string
		stallTarget string // "dcverify" or "devmap"
	}{
		{name: "stalled_dcverify", stallTarget: "dcverify"},
		{name: "stalled_devmap", stallTarget: "devmap"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fx := newGitHTTPFixture(t, "")
			baseSHA := fx.commitFile("pkg/a.go", "package pkg\n\nfunc A() int { return 1 }\n", "base")
			runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", baseSHA)
			headSHA := fx.commitFile("pkg/a.go", "package pkg\n\nfunc A() int { return 2 }\n", "head")
			fx.pushAll()

			pidFile := filepath.Join(t.TempDir(), "stalled.pid")
			dcverifyBin := writeFakeDCVerify(t, "")
			devmapBin := writeFakeDevMap(t, "")

			if tc.stallTarget == "dcverify" {
				dcverifyBin = filepath.Join(t.TempDir(), "dcverify")
				script := fmt.Sprintf("#!/bin/sh\necho $$ > %q\nexec sleep 30\n", pidFile)
				if err := os.WriteFile(dcverifyBin, []byte(script), 0o755); err != nil {
					t.Fatalf("write stalled dcverify: %v", err)
				}
			} else {
				devmapBin = filepath.Join(t.TempDir(), "devmap")
				script := fmt.Sprintf(`#!/bin/sh
subcmd=""
is_help=0
for arg in "$@"; do
  case "$arg" in
    --help) is_help=1 ;;
    manifest) subcmd="$arg" ;;
  esac
done
if [ "$subcmd" = "manifest" ] && [ "$is_help" = "1" ]; then
  echo "Usage: devmap manifest --graph-output <PATH>"
  exit 0
fi
echo $$ > %q
exec sleep 30
`, pidFile)
				if err := os.WriteFile(devmapBin, []byte(script), 0o755); err != nil {
					t.Fatalf("write stalled devmap: %v", err)
				}
			}

			beforeGoroutines := runtime.NumGoroutine()
			runner := &CLIRunner{
				DCVerifyBin: dcverifyBin,
				DevMapBin:   devmapBin,
				BuildIndex:  true,
				Timeout:     1200 * time.Millisecond,
			}

			start := time.Now()
			res, err := runner.RunSuite(context.Background(), RunRequest{
				Owner:      "acme",
				Repo:       "widget",
				CloneURL:   fx.cloneURL,
				BaseRef:    "main",
				BaseSHA:    baseSHA,
				HeadSHA:    headSHA,
				PullNumber: 90,
				EventType:  "pull_request",
			})
			elapsed := time.Since(start)

			if err != nil {
				t.Fatalf("RunSuite returned top-level error instead of bounded PRGateErr: %v", err)
			}
			if res.PRGateErr == nil {
				t.Fatalf("expected non-nil PRGateErr on stalled %s", tc.stallTarget)
			}
			if res.Verify.Passed {
				t.Fatalf("expected Verify.Passed=false on timeout")
			}
			if elapsed > 8*time.Second {
				t.Fatalf("RunSuite did not enforce Timeout cleanly: elapsed=%s", elapsed)
			}

			if rawPID, readErr := os.ReadFile(pidFile); readErr == nil {
				if pid, convErr := strconv.Atoi(strings.TrimSpace(string(rawPID))); convErr == nil && pid > 0 {
					deadline := time.Now().Add(2 * time.Second)
					for time.Now().Before(deadline) {
						if killErr := syscall.Kill(pid, 0); killErr != nil {
							break
						}
						time.Sleep(25 * time.Millisecond)
					}
					if killErr := syscall.Kill(pid, 0); killErr == nil {
						_ = syscall.Kill(pid, syscall.SIGKILL)
						t.Fatalf("stalled %s child pid=%d survived timeout", tc.stallTarget, pid)
					}
				}
			}

			// Allow short settling for background Wait goroutines to finish reaping.
			deadline := time.Now().Add(3 * time.Second)
			for time.Now().Before(deadline) {
				if runtime.NumGoroutine() <= beforeGoroutines+4 {
					break
				}
				time.Sleep(25 * time.Millisecond)
			}
			afterGoroutines := runtime.NumGoroutine()
			if afterGoroutines > beforeGoroutines+4 {
				t.Fatalf("goroutine leak detected after %s timeout: before=%d after=%d", tc.stallTarget, beforeGoroutines, afterGoroutines)
			}
		})
	}
}
