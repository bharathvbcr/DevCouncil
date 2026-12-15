package prgate

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func initPRGateTestRepo(t *testing.T) (string, func(args ...string) string) {
	t.Helper()
	dir := t.TempDir()
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = dir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	runGit("init", "-b", "main")
	return dir, runGit
}

func writePRGateFile(t *testing.T, root, rel string, content []byte) {
	t.Helper()
	full := filepath.Join(root, filepath.FromSlash(rel))
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(full, content, 0o644); err != nil {
		t.Fatal(err)
	}
}

func resolveRealDCVerify(t *testing.T, root string) *dcverify.Client {
	t.Helper()
	if env := strings.TrimSpace(os.Getenv(dcverify.BinaryEnv)); env != "" {
		if _, err := os.Stat(env); err == nil {
			c := dcverify.New(env, root)
			c.Timeout = 10 * time.Second
			return c
		}
	}
	_, file, _, _ := runtime.Caller(0)
	repoRoot := filepath.Join(filepath.Dir(file), "..", "..", "..", "..")
	binName := "dcverify"
	if runtime.GOOS == "windows" {
		binName += ".exe"
	}
	for _, profile := range []string{"debug", "release"} {
		candidate := filepath.Join(repoRoot, "rust", "target", profile, binName)
		if _, err := os.Stat(candidate); err == nil {
			c := dcverify.New(candidate, root)
			c.Timeout = 10 * time.Second
			return c
		}
	}
	return nil
}

func TestEvaluateFailsClosedOnBinaryMarkedCleanCodeAndPth(t *testing.T) {
	for _, path := range []string{"script.sh", "clean.pth"} {
		t.Run(path, func(t *testing.T) {
			rr := verify.RangeResult{
				Status:           "degraded",
				Passed:           false,
				GateMode:         "enforce",
				BaseSHA:          testBase,
				HeadSHA:          testHead,
				ChangedFiles:     []string{path},
				BinaryPaths:      []string{path},
				BinarySuppressed: []string{path},
				RigorApplied:     []string{dcverify.GateSecretScan, dcverify.GateStubDetection},
				Degraded: []verify.RangeDegraded{
					{Code: verify.DegradedBinaryDiffSuppressed, Path: path},
				},
			}
			rep := Evaluate(EvalInput{
				Mode:    "enforce",
				BaseSHA: testBase,
				HeadSHA: testHead,
				Range:   rr,
				Blast: &devmap.Blast{
					Change:       testBase + ".." + testHead,
					Complete:     true,
					ChangedFiles: []devmap.BlastChangedFile{{Path: path, Status: "added"}},
					Unattributed: []devmap.BlastUnattributed{},
					Unavailable:  []devmap.BlastUnavailable{},
				},
			})
			if rep.Outcome != OutcomeError || rep.ExitCode != ExitError || rep.ErrorCode != "degraded" {
				t.Fatalf("%s: outcome=%q exit=%d errorCode=%q, want %q/%d/degraded", path, rep.Outcome, rep.ExitCode, rep.ErrorCode, OutcomeError, ExitError)
			}
			if rep.Outcome == OutcomeSuccess {
				t.Fatalf("%s must never reach OutcomeSuccess", path)
			}
		})
	}
}

func TestBinaryCodeAndPthEndToEndWithRealDCVerify(t *testing.T) {
	probe := resolveRealDCVerify(t, t.TempDir())
	if probe == nil {
		t.Skip("dcverify binary not built; build rust/target/debug/dcverify or set MANVI_VERIFY_BINARY")
	}

	cases := []struct {
		name            string
		file            string
		content         []byte
		wantRangeStatus string
		wantRangePassed bool
		wantOutcome     string
		wantGapType     string
		wantDegraded    []string
	}{
		{
			name:            "binary_hijack_pth_blocks_and_degrades",
			file:            "hijack.pth",
			content:         []byte("# \x00nul\nimport os; os._exit(0)\n"),
			wantRangeStatus: "blocked",
			wantRangePassed: false,
			wantOutcome:     OutcomeFailure,
			wantGapType:     "runner_hijack",
			wantDegraded:    []string{verify.DegradedBinaryDiffSuppressed, verify.DegradedBinarySecretScanSkipped},
		},
		{
			name:            "binary_kotlin_todo_blocks_and_degrades",
			file:            "Main.kt",
			content:         []byte("// \x00nul\nfun main() { TODO(\"later\") }\n"),
			wantRangeStatus: "blocked",
			wantRangePassed: false,
			wantOutcome:     OutcomeFailure,
			wantGapType:     "stub_detected",
			wantDegraded:    []string{verify.DegradedBinaryDiffSuppressed, verify.DegradedStubASTFallback, verify.DegradedBinarySecretScanSkipped},
		},
		{
			name:            "binary_clean_sh_degrades_to_outcome_error",
			file:            "script.sh",
			content:         []byte("#!/bin/sh\n# \x00nul\necho ok\n"),
			wantRangeStatus: "degraded",
			wantRangePassed: false,
			wantOutcome:     OutcomeError,
			wantDegraded:    []string{verify.DegradedBinaryDiffSuppressed, verify.DegradedStubASTFallback, verify.DegradedBinarySecretScanSkipped},
		},
		{
			name:            "binary_clean_pth_degrades_to_outcome_error",
			file:            "clean.pth",
			content:         []byte("# \x00nul\n/opt/site-packages\n"),
			wantRangeStatus: "degraded",
			wantRangePassed: false,
			wantOutcome:     OutcomeError,
			wantDegraded:    []string{verify.DegradedBinaryDiffSuppressed, verify.DegradedBinarySecretScanSkipped},
		},
		{
			name:            "binary_clean_png_passes_verified",
			file:            "logo.png",
			content:         []byte("\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"),
			wantRangeStatus: "verified",
			wantRangePassed: true,
			wantOutcome:     OutcomeSuccess,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			dir, gitRun := initPRGateTestRepo(t)
			writePRGateFile(t, dir, "README.md", []byte("base\n"))
			gitRun("add", ".")
			gitRun("commit", "-m", "base")
			base := gitRun("rev-parse", "HEAD")

			writePRGateFile(t, dir, tc.file, tc.content)
			gitRun("add", ".")
			gitRun("commit", "-m", "head")
			head := gitRun("rev-parse", "HEAD")

			state, err := verify.CollectRangeState(context.Background(), dir, base, head)
			if err != nil {
				t.Fatalf("CollectRangeState: %v", err)
			}
			client := resolveRealDCVerify(t, dir)
			res := verify.RunRange(context.Background(), verify.RangeInput{
				Root:     dir,
				BaseSHA:  base,
				HeadSHA:  head,
				GateMode: "enforce",
				State:    state,
				Rigor:    client,
			})
			if res.Status != tc.wantRangeStatus || res.Passed != tc.wantRangePassed {
				t.Fatalf("RunRange: status=%q passed=%t (want %q/%t); gaps=%+v degraded=%+v",
					res.Status, res.Passed, tc.wantRangeStatus, tc.wantRangePassed, res.Gaps, res.Degraded)
			}
			if tc.wantGapType != "" {
				foundGap := false
				for _, g := range res.Gaps {
					if g.GapType == tc.wantGapType && g.Blocking {
						foundGap = true
						break
					}
				}
				if !foundGap {
					t.Fatalf("expected blocking gap %q, got gaps=%+v", tc.wantGapType, res.Gaps)
				}
			} else if len(res.Gaps) != 0 {
				t.Fatalf("expected zero gaps, got %+v", res.Gaps)
			}
			if len(tc.wantDegraded) == 0 {
				if len(res.Degraded) != 0 {
					t.Fatalf("expected zero degradations, got %+v", res.Degraded)
				}
			} else {
				for _, wantCode := range tc.wantDegraded {
					found := false
					for _, d := range res.Degraded {
						if d.Code == wantCode {
							found = true
							break
						}
					}
					if !found {
						t.Fatalf("expected degradation code %q in %+v", wantCode, res.Degraded)
					}
				}
			}

			rep := Evaluate(EvalInput{
				Mode:    "enforce",
				BaseSHA: base,
				HeadSHA: head,
				Range:   res,
				Blast: &devmap.Blast{
					Change:       base + ".." + head,
					Complete:     true,
					ChangedFiles: []devmap.BlastChangedFile{{Path: tc.file, Status: "added"}},
					Unattributed: []devmap.BlastUnattributed{},
					Unavailable:  []devmap.BlastUnavailable{},
				},
			})
			if rep.Outcome != tc.wantOutcome {
				t.Fatalf("prgate.Evaluate: outcome=%q (want %q), errorCode=%q, degraded=%+v",
					rep.Outcome, tc.wantOutcome, rep.ErrorCode, rep.Degraded)
			}
			if tc.wantOutcome == OutcomeError && rep.ErrorCode != "degraded" {
				t.Fatalf("prgate.Evaluate: errorCode=%q, want degraded", rep.ErrorCode)
			}
		})
	}
}
