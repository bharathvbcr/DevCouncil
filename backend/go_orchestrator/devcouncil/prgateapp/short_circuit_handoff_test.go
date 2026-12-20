package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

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

func (n *recordingNotifier) count() int {
	n.mu.Lock()
	defer n.mu.Unlock()
	return len(n.intents)
}

func writeSentinelBinary(t *testing.T, name, markerPath string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script sentinels require unix")
	}
	binDir := t.TempDir()
	binPath := filepath.Join(binDir, name)
	script := fmt.Sprintf("#!/bin/sh\necho invoked >> %q\nexit 99\n", markerPath)
	if err := os.WriteFile(binPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write sentinel %s: %v", name, err)
	}
	return binPath
}

func TestCLIRunnerShortCircuitsOnStage1Collision(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script sentinels require unix")
	}

	tests := []struct {
		name      string
		setupRepo func(t *testing.T) (cloneURL, baseSHA, headSHA, sibHeadSHA string)
		wantDup   bool
		wantConf  bool
	}{
		{
			name: "exact_duplicate_patch_id",
			setupRepo: func(t *testing.T) (string, string, string, string) {
				fx := newGitHTTPFixture(t, "")
				baseSHA := fx.commitFile("shared.go", "package app\n\nfunc Version() int { return 1 }\n", "base")

				runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-target", baseSHA)
				headSHA := fx.commitFile("shared.go", "package app\n\nfunc Version() int { return 2 }\n", "target change")

				runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-sibling", baseSHA)
				sibSHA := fx.commitFile("shared.go", "package app\n\nfunc Version() int { return 2 }\n", "duplicate sibling change")

				fx.pushAll()
				return fx.cloneURL, baseSHA, headSHA, sibSHA
			},
			wantDup: true,
		},
		{
			name: "three_way_merge_tree_conflict",
			setupRepo: func(t *testing.T) (string, string, string, string) {
				fx := newGitHTTPFixture(t, "")
				baseSHA := fx.commitFile("shared.go", "package app\n\nfunc Version() int { return 1 }\n", "base")

				runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-target", baseSHA)
				headSHA := fx.commitFile("shared.go", "package app\n\nfunc Version() int { return 2 }\n", "target change")

				runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr-sibling", baseSHA)
				sibSHA := fx.commitFile("shared.go", "package app\n\nfunc Version() int { return 3 }\n", "conflicting sibling change")

				fx.pushAll()
				return fx.cloneURL, baseSHA, headSHA, sibSHA
			},
			wantConf: true,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			cloneURL, baseSHA, headSHA, sibHeadSHA := tc.setupRepo(t)
			markerDir := t.TempDir()
			dcverifyMarker := filepath.Join(markerDir, "dcverify.invoked")
			devcouncilMarker := filepath.Join(markerDir, "devcouncil.invoked")
			devmapMarker := filepath.Join(markerDir, "devmap.invoked")

			runner := &CLIRunner{
				DevCouncilBin: writeSentinelBinary(t, "devcouncil", devcouncilMarker),
				DCVerifyBin:   writeSentinelBinary(t, "dcverify", dcverifyMarker),
				DevMapBin:     writeSentinelBinary(t, "devmap", devmapMarker),
				BuildIndex:    true,
				Timeout:       30 * time.Second,
			}

			req := RunRequest{
				Owner:      "acme",
				Repo:       "widget",
				CloneURL:   cloneURL,
				BaseRef:    "main",
				BaseSHA:    baseSHA,
				HeadSHA:    headSHA,
				PullNumber: 42,
				EventType:  "pull_request",
				Siblings: []SiblingPR{
					{
						Number:           17,
						BaseSHA:          baseSHA,
						HeadSHA:          sibHeadSHA,
						OverlappingPaths: []string{"shared.go"},
					},
				},
			}

			suite, err := runner.RunSuite(context.Background(), req)
			if err != nil {
				t.Fatalf("RunSuite returned unexpected error: %v", err)
			}
			if !suite.ShortCircuitedByDedup {
				t.Fatalf("expected ShortCircuitedByDedup=true, got false (dedup=%+v)", suite.Dedup)
			}
			if !suite.Dedup.HasBlockingCollision() {
				t.Fatalf("expected Dedup.HasBlockingCollision()=true, got false (dedup=%+v)", suite.Dedup)
			}
			if suite.Dedup.MergeQueuePlan != nil {
				t.Fatalf("expected Stage 4 MergeQueuePlan to be skipped (nil), got %+v", suite.Dedup.MergeQueuePlan)
			}

			foundDup, foundConf := false, false
			for _, ov := range suite.Dedup.Overlaps {
				if ov.DuplicatePatch {
					foundDup = true
				}
				if ov.HasConflict {
					foundConf = true
				}
			}
			if tc.wantDup && !foundDup {
				t.Fatalf("expected duplicate patch in Dedup.Overlaps, got %+v", suite.Dedup.Overlaps)
			}
			if tc.wantConf && !foundConf {
				t.Fatalf("expected 3-way merge conflict in Dedup.Overlaps, got %+v", suite.Dedup.Overlaps)
			}

			for stage, marker := range map[string]string{
				"Stage 2 (dcverify)":   dcverifyMarker,
				"Stage 3 (devcouncil)": devcouncilMarker,
				"Stage 4 (devmap)":     devmapMarker,
			} {
				if _, statErr := os.Stat(marker); !os.IsNotExist(statErr) {
					t.Fatalf("%s should have been skipped on Stage 1 collision, but sentinel marker %q exists", stage, marker)
				}
			}

			// Legacy Runner.Run must also fail closed when Stage 1 short-circuits.
			if _, runErr := runner.Run(context.Background(), req); runErr == nil {
				t.Fatal("expected CLIRunner.Run to fail closed when Stage 1 short-circuits")
			}
		})
	}
}

func TestServerProcessJobShortCircuitPublishesFailClosedChecksWithoutAutoFixIntent(t *testing.T) {
	gh := &fakeGitHub{}
	notifier := &recordingNotifier{}
	runner := &fakeSuiteRunner{
		result: SuiteResult{
			ShortCircuitedByDedup: true,
			Dedup: DedupReport{
				BaseRef:           "main",
				BaseSHA:           testBaseSHA,
				HeadSHA:           testHeadSHA,
				InspectedSiblings: 2,
				FetchedSiblings:   1,
				Overlaps: []SiblingOverlap{
					{
						Number:           17,
						HeadSHA:          "3333333333333333333333333333333333333333",
						DuplicatePatch:   true,
						HasConflict:      true,
						OverlappingPaths: []string{"shared.go"},
						ConflictPaths:    []string{"shared.go"},
					},
				},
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

	srv.processJob(prGateJob{
		deliveryID: "delivery-short-circuit-1",
		eventType:  "pull_request",
		owner:      "acme",
		repoName:   "widget",
		pullNumber: 42,
		baseRef:    "main",
		baseSHA:    testBaseSHA,
		headSHA:    testHeadSHA,
		headRef:    "feat/dup",
		repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
		},
		installation: InstallationRef{ID: 777},
	})

	checks := gh.allCompletedCheckRuns()
	for _, name := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
		cr, ok := checks[name]
		if !ok {
			t.Fatalf("expected completed Check Run %q to be published, got keys=%v", name, checks)
		}
		if cr.Conclusion != "failure" {
			t.Fatalf("Check Run %q conclusion = %q, want failure (must remain fail-closed)", name, cr.Conclusion)
		}
	}

	prGateCR := checks[CheckRunName]
	if !strings.Contains(prGateCR.Output.Summary, "Stage 1") || !strings.Contains(prGateCR.Output.Summary, DedupCheckRunName) {
		t.Fatalf("expected devcouncil/pr-gate summary to explain Stage 1 short-circuit, got %q", prGateCR.Output.Summary)
	}
	if strings.Contains(prGateCR.Output.Summary, AutoFixIntentSchema) {
		t.Fatalf("expected AutoFixIntent to be suppressed on Stage 1 short-circuit, got summary:\n%s", prGateCR.Output.Summary)
	}

	verifyCR := checks[VerifyCheckRunName]
	if !strings.Contains(verifyCR.Output.Summary, "Stage 1") || !strings.Contains(verifyCR.Output.Summary, DedupCheckRunName) {
		t.Fatalf("expected devcouncil/verify summary to explain Stage 1 short-circuit, got %q", verifyCR.Output.Summary)
	}

	if got := notifier.count(); got != 0 {
		t.Fatalf("expected 0 AutoFixIntent notifications on Stage 1 short-circuit, got %d", got)
	}
}

func TestCLIRunnerWritesPrecomputedVerifyHandoffOutsideRepo(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}

	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("app.go", "package app\n\nfunc Run() int { return 1 }\n", "base")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", baseSHA)
	headSHA := fx.commitFile("app.go", "package app\n\nfunc Run() int { return 2 }\n", "head")
	// Advance main after branching so baseSHA != mergeBaseSHA.
	runGit(t, fx.workDir, "checkout", "--quiet", "main")
	newBaseSHA := fx.commitFile("other.go", "package app\n\nfunc Other() int { return 9 }\n", "main advance")
	fx.pushAll()

	countFile := filepath.Join(t.TempDir(), "dcverify.count")
	fakeDCVerify := filepath.Join(t.TempDir(), "dcverify")
	dcverifyJSON := `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["app.go"],"untouched_planned":[],"findings":[],"coverage_unmeasured":["app.go"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":1,"substantive_lines":1}]}}`
	dcverifyScript := fmt.Sprintf("#!/bin/sh\necho x >> %q\ncat >/dev/null\nprintf '%%s\\n' '%s'\n", countFile, dcverifyJSON)
	if err := os.WriteFile(fakeDCVerify, []byte(dcverifyScript), 0o755); err != nil {
		t.Fatalf("write fake dcverify: %v", err)
	}

	capturedHandoff := filepath.Join(t.TempDir(), "captured-handoff.json")
	capturedRepoDir := filepath.Join(t.TempDir(), "captured-repo-dir.txt")
	capturedHandoffPath := filepath.Join(t.TempDir(), "captured-handoff-path.txt")
	fakeDevCouncil := filepath.Join(t.TempDir(), "devcouncil")
	devcouncilScript := fmt.Sprintf(`#!/bin/sh
set -eu
repo=""
base=""
head=""
json_out=""
precomputed=""
while [ $# -gt 0 ]; do
  case "$1" in
    --repo) repo="$2"; shift 2 ;;
    --base) base="$2"; shift 2 ;;
    --head) head="$2"; shift 2 ;;
    --json-out) json_out="$2"; shift 2 ;;
    --precomputed-verify-json) precomputed="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ -z "$precomputed" ]; then
  echo "missing --precomputed-verify-json" >&2
  exit 11
fi
printf '%%s' "$repo" > %q
printf '%%s' "$precomputed" > %q
cp "$precomputed" %q
mb="$(git -C "$repo" merge-base "$base" "$head")"
cat > "$json_out" <<EOF
{"schema":"devcouncil.pr_gate/v1","outcome":"success","exit_code":0,"mode":"enforce","base_sha":"$base","head_sha":"$head","merge_base_sha":"$mb"}
EOF
`, capturedRepoDir, capturedHandoffPath, capturedHandoff)
	if err := os.WriteFile(fakeDevCouncil, []byte(devcouncilScript), 0o755); err != nil {
		t.Fatalf("write fake devcouncil: %v", err)
	}

	runner := &CLIRunner{
		DevCouncilBin: fakeDevCouncil,
		DCVerifyBin:   fakeDCVerify,
		Timeout:       30 * time.Second,
	}
	suite, err := runner.RunSuite(context.Background(), RunRequest{
		Owner:      "acme",
		Repo:       "widget",
		CloneURL:   fx.cloneURL,
		BaseRef:    "main",
		BaseSHA:    newBaseSHA,
		HeadSHA:    headSHA,
		PullNumber: 12,
		EventType:  "pull_request",
	})
	if err != nil {
		t.Fatalf("RunSuite failed: %v", err)
	}
	if suite.PRGateErr != nil {
		t.Fatalf("PRGateErr = %v", suite.PRGateErr)
	}
	if !suite.Verify.Passed {
		t.Fatalf("expected Verify.Passed=true, got %+v", suite.Verify)
	}

	// Verify handoff path was strictly outside checkout.repoDir.
	repoDirBytes, _ := os.ReadFile(capturedRepoDir)
	handoffPathBytes, _ := os.ReadFile(capturedHandoffPath)
	if err := ensurePathOutside(string(repoDirBytes), string(handoffPathBytes)); err != nil {
		t.Fatalf("handoff path must be outside repoDir: %v", err)
	}

	raw, err := os.ReadFile(capturedHandoff)
	if err != nil {
		t.Fatalf("read captured handoff: %v", err)
	}
	var handoff verify.PrecomputedRangeHandoff
	if err := json.Unmarshal(raw, &handoff); err != nil {
		t.Fatalf("unmarshal handoff: %v", err)
	}
	if handoff.BaseSHA != newBaseSHA || handoff.MergeBaseSHA != baseSHA || handoff.HeadSHA != headSHA || handoff.GateMode != "enforce" {
		t.Fatalf("unexpected handoff metadata: %+v (want base=%s merge_base=%s head=%s)", handoff, newBaseSHA, baseSHA, headSHA)
	}
	if handoff.Result.BaseSHA != baseSHA || handoff.Result.HeadSHA != headSHA || !handoff.Result.Passed {
		t.Fatalf("unexpected handoff result: %+v", handoff.Result)
	}
	if len(handoff.Result.ChangedFiles) != 1 || handoff.Result.ChangedFiles[0] != "app.go" {
		t.Fatalf("expected merge-base range changed_files=[app.go] (not other.go from advanced main), got %v", handoff.Result.ChangedFiles)
	}

	countBytes, err := os.ReadFile(countFile)
	if err != nil {
		t.Fatalf("read dcverify count: %v", err)
	}
	lines := strings.Split(strings.TrimSpace(string(countBytes)), "\n")
	if len(lines) != 1 {
		t.Fatalf("expected dcverify to be invoked once, got %d invocations", len(lines))
	}
}
