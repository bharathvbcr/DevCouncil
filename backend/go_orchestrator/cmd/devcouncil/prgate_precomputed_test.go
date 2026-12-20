package main

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/cgi"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgateapp"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func writePrecomputedHandoffFile(t *testing.T, path string, handoff verify.PrecomputedRangeHandoff) {
	t.Helper()
	b, err := json.Marshal(handoff)
	if err != nil {
		t.Fatalf("marshal handoff: %v", err)
	}
	if err := os.WriteFile(path, b, 0o600); err != nil {
		t.Fatalf("write handoff %q: %v", path, err)
	}
}

func makeCountingFakeDCVerify(t *testing.T, jsonReply string) (binPath, countFile string) {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	dir := t.TempDir()
	countFile = filepath.Join(dir, "dcverify.count")
	binPath = filepath.Join(dir, "dcverify")
	script := fmt.Sprintf("#!/bin/sh\necho invoked >> %q\ncat >/dev/null\nprintf '%%s\\n' '%s'\n", countFile, jsonReply)
	if err := os.WriteFile(binPath, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return binPath, countFile
}

func countInvocations(t *testing.T, countFile string) int {
	t.Helper()
	raw, err := os.ReadFile(countFile)
	if os.IsNotExist(err) {
		return 0
	}
	if err != nil {
		t.Fatalf("read count file %q: %v", countFile, err)
	}
	trimmed := strings.TrimSpace(string(raw))
	if trimmed == "" {
		return 0
	}
	return len(strings.Split(trimmed, "\n"))
}

func TestPRGatePrecomputedVerifyJSONValidation(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}

	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	dcverifyBin, dcverifyCount := makeCountingFakeDCVerify(t, e2eCleanDCVerify)

	validHandoff := verify.PrecomputedRangeHandoff{
		BaseSHA:      base,
		MergeBaseSHA: base,
		HeadSHA:      head,
		GateMode:     "enforce",
		Result: verify.RangeResult{
			Status:       "verified",
			Passed:       true,
			GateMode:     "enforce",
			BaseSHA:      base,
			HeadSHA:      head,
			ChangedFiles: []string{"app.go"},
			RigorApplied: []string{"secret_scan", "stub_detection"},
			Gaps:         []verify.Gap{},
			Degraded:     []verify.RangeDegraded{},
			Checks: []verify.CheckStatus{
				{Name: "secret_scan", Status: verify.CheckStatusPassed},
				{Name: "stub_detection", Status: verify.CheckStatusPassed},
			},
		},
	}

	// 1. Valid external handoff succeeds without invoking dcverify.
	t.Run("valid_external_handoff_skips_dcverify", func(t *testing.T) {
		handoffPath := filepath.Join(t.TempDir(), "handoff.json")
		writePrecomputedHandoffFile(t, handoffPath, validHandoff)

		stdout, restoreOut := swapStdout(t)
		stderr, restoreErr := swapStderr(t)
		code := dispatch([]string{
			"pr-gate",
			"--repo", repo,
			"--base", base,
			"--head", head,
			"--mode", "enforce",
			"--devmap", devmapBin,
			"--dcverify", dcverifyBin,
			"--precomputed-verify-json", handoffPath,
			"--format", "json",
		})
		restoreErr()
		restoreOut()

		if code != prgate.ExitPass {
			t.Fatalf("exit=%d want 0\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
		}
		if got := countInvocations(t, dcverifyCount); got != 0 {
			t.Fatalf("expected dcverify not to be invoked when valid handoff is supplied, got %d invocations", got)
		}
		var rep prgate.Report
		if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
			t.Fatalf("unmarshal report: %v\n%s", err, stdout.String())
		}
		if rep.Outcome != prgate.OutcomeSuccess {
			t.Fatalf("outcome=%q want success", rep.Outcome)
		}
	})

	// 2. Reject path inside repository root.
	t.Run("rejects_path_inside_repo", func(t *testing.T) {
		inRepoPath := filepath.Join(repo, "handoff.json")
		writePrecomputedHandoffFile(t, inRepoPath, validHandoff)
		t.Cleanup(func() { _ = os.Remove(inRepoPath) })

		_, restoreOut := swapStdout(t)
		_, restoreErr := swapStderr(t)
		code := dispatch([]string{
			"pr-gate",
			"--repo", repo,
			"--base", base,
			"--head", head,
			"--mode", "enforce",
			"--devmap", devmapBin,
			"--precomputed-verify-json", inRepoPath,
			"--format", "json",
		})
		restoreErr()
		restoreOut()

		if code != prgate.ExitError {
			t.Fatalf("expected ExitError (%d) for in-repo handoff path, got %d", prgate.ExitError, code)
		}
	})

	// 3. Reject symlink outside repo pointing inside repo.
	t.Run("rejects_symlink_into_repo", func(t *testing.T) {
		inRepoPath := filepath.Join(repo, "target-handoff.json")
		writePrecomputedHandoffFile(t, inRepoPath, validHandoff)
		t.Cleanup(func() { _ = os.Remove(inRepoPath) })

		linkPath := filepath.Join(t.TempDir(), "escape-link.json")
		if err := os.Symlink(inRepoPath, linkPath); err != nil {
			t.Fatalf("symlink: %v", err)
		}

		_, restoreOut := swapStdout(t)
		_, restoreErr := swapStderr(t)
		code := dispatch([]string{
			"pr-gate",
			"--repo", repo,
			"--base", base,
			"--head", head,
			"--mode", "enforce",
			"--devmap", devmapBin,
			"--precomputed-verify-json", linkPath,
			"--format", "json",
		})
		restoreErr()
		restoreOut()

		if code != prgate.ExitError {
			t.Fatalf("expected ExitError (%d) for symlink pointing inside repo, got %d", prgate.ExitError, code)
		}
	})

	// 4. Reject mismatched SHAs, mode, and malformed JSON.
	otherSHA := strings.Repeat("a", 40)
	invalidCases := []struct {
		name  string
		write func(path string)
	}{
		{
			name: "mismatched_base_sha",
			write: func(path string) {
				h := validHandoff
				h.BaseSHA = otherSHA
				writePrecomputedHandoffFile(t, path, h)
			},
		},
		{
			name: "mismatched_merge_base_sha",
			write: func(path string) {
				h := validHandoff
				h.MergeBaseSHA = otherSHA
				writePrecomputedHandoffFile(t, path, h)
			},
		},
		{
			name: "mismatched_head_sha",
			write: func(path string) {
				h := validHandoff
				h.HeadSHA = otherSHA
				writePrecomputedHandoffFile(t, path, h)
			},
		},
		{
			name: "mismatched_gate_mode",
			write: func(path string) {
				h := validHandoff
				h.GateMode = "advisory"
				h.Result.GateMode = "advisory"
				writePrecomputedHandoffFile(t, path, h)
			},
		},
		{
			name: "mismatched_inner_result_head_sha",
			write: func(path string) {
				h := validHandoff
				h.Result.HeadSHA = otherSHA
				writePrecomputedHandoffFile(t, path, h)
			},
		},
		{
			name: "malformed_json",
			write: func(path string) {
				if err := os.WriteFile(path, []byte("{not valid json"), 0o600); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "unknown_json_field",
			write: func(path string) {
				if err := os.WriteFile(path, []byte(`{"base_sha":"`+base+`","unexpected":true}`), 0o600); err != nil {
					t.Fatal(err)
				}
			},
		},
	}

	for _, tc := range invalidCases {
		t.Run(tc.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "handoff.json")
			tc.write(path)

			_, restoreOut := swapStdout(t)
			_, restoreErr := swapStderr(t)
			code := dispatch([]string{
				"pr-gate",
				"--repo", repo,
				"--base", base,
				"--head", head,
				"--mode", "enforce",
				"--devmap", devmapBin,
				"--precomputed-verify-json", path,
				"--format", "json",
			})
			restoreErr()
			restoreOut()

			if code != prgate.ExitError {
				t.Fatalf("[%s] expected ExitError (%d), got %d", tc.name, prgate.ExitError, code)
			}
		})
	}
}

func TestPRGateCLIRunnerCleanRunInvokesDCVerifyOnceAndMatchesFindings(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}

	execPathOut, err := exec.Command("git", "--exec-path").Output()
	if err != nil {
		t.Skipf("git --exec-path unavailable: %v", err)
	}
	httpBackend := filepath.Join(strings.TrimSpace(string(execPathOut)), "git-http-backend")
	if _, err := os.Stat(httpBackend); err != nil {
		t.Skipf("git-http-backend unavailable: %v", err)
	}

	// Build the real devcouncil binary so CLIRunner.RunSuite exercises the real
	// Stage 2 -> Stage 3 `--precomputed-verify-json` subprocess boundary.
	binDir := t.TempDir()
	devcouncilBin := filepath.Join(binDir, "devcouncil")
	buildCmd := exec.Command("go", "build", "-o", devcouncilBin, ".")
	buildCmd.Env = append(os.Environ(), "GOWORK=off")
	if out, err := buildCmd.CombinedOutput(); err != nil {
		t.Fatalf("go build devcouncil failed: %v\n%s", err, string(out))
	}

	for _, tc := range []struct {
		name          string
		dcverifyReply string
		wantOutcome   string
		wantGaps      int
	}{
		{
			name:          "clean_pr",
			dcverifyReply: e2eCleanDCVerify,
			wantOutcome:   prgate.OutcomeSuccess,
			wantGaps:      0,
		},
		{
			name:          "blocking_findings_match_across_stages",
			dcverifyReply: e2eSecretDCVerify,
			wantOutcome:   prgate.OutcomeFailure,
			wantGaps:      2,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rootDir := t.TempDir()
			bareDir := filepath.Join(rootDir, "repo.git")
			workDir := filepath.Join(rootDir, "work")

			runGit := func(dir string, args ...string) string {
				t.Helper()
				cmd := exec.Command("git", args...)
				cmd.Dir = dir
				cmd.Env = append(os.Environ(),
					"GIT_AUTHOR_NAME=test",
					"GIT_AUTHOR_EMAIL=test@example.com",
					"GIT_COMMITTER_NAME=test",
					"GIT_COMMITTER_EMAIL=test@example.com",
					"GIT_CONFIG_NOSYSTEM=1",
					"GIT_CONFIG_GLOBAL=/dev/null",
				)
				out, err := cmd.CombinedOutput()
				if err != nil {
					t.Fatalf("git %v in %s: %v\n%s", args, dir, err, string(out))
				}
				return strings.TrimSpace(string(out))
			}

			runGit(rootDir, "init", "--bare", "--quiet", bareDir)
			runGit(bareDir, "config", "http.uploadpack", "true")
			runGit(bareDir, "config", "uploadpack.allowAnySHA1InWant", "true")
			runGit(bareDir, "config", "uploadpack.allowReachableSHA1InWant", "true")

			runGit(rootDir, "init", "--quiet", "-b", "main", workDir)
			writeRepoFile(t, workDir, "app.go", "package app\nfunc Run() int { return 1 }\n")
			runGit(workDir, "add", ".")
			runGit(workDir, "commit", "--quiet", "-m", "base")
			baseSHA := runGit(workDir, "rev-parse", "HEAD")

			writeRepoFile(t, workDir, "app.go", "package app\nfunc Run() int { return 2 }\n")
			runGit(workDir, "add", ".")
			runGit(workDir, "commit", "--quiet", "-m", "head")
			headSHA := runGit(workDir, "rev-parse", "HEAD")
			runGit(workDir, "push", "--quiet", bareDir, "--all")

			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				handler := &cgi.Handler{
					Path: httpBackend,
					Dir:  rootDir,
					Env: []string{
						"GIT_PROJECT_ROOT=" + rootDir,
						"GIT_HTTP_EXPORT_ALL=1",
						"PATH=" + os.Getenv("PATH"),
					},
				}
				handler.ServeHTTP(w, r)
			}))
			defer srv.Close()

			dcverifyBin, dcverifyCount := makeCountingFakeDCVerify(t, tc.dcverifyReply)
			devmapBin := makeFakeDevmapForPRGate(t, baseSHA, headSHA)
			dcredactBin := makeFakeDCRedactForPRGate(t)

			runner := &prgateapp.CLIRunner{
				DevCouncilBin: devcouncilBin,
				DevMapBin:     devmapBin,
				DCVerifyBin:   dcverifyBin,
				DCRedactBin:   dcredactBin,
				BuildIndex:    false,
				Timeout:       time.Minute,
			}

			suite, err := runner.RunSuite(context.Background(), prgateapp.RunRequest{
				Owner:      "acme",
				Repo:       "widget",
				CloneURL:   srv.URL + "/repo.git",
				BaseRef:    "main",
				BaseSHA:    baseSHA,
				HeadSHA:    headSHA,
				PullNumber: 55,
				EventType:  "pull_request",
			})
			if err != nil {
				t.Fatalf("RunSuite failed: %v", err)
			}
			if suite.PRGateErr != nil {
				t.Fatalf("PRGateErr = %v", suite.PRGateErr)
			}
			if suite.ShortCircuitedByDedup {
				t.Fatalf("expected clean run not to short-circuit")
			}

			// Critical assertion: dcverify ran exactly ONCE across Stages 2 and 3.
			if got := countInvocations(t, dcverifyCount); got != 1 {
				t.Fatalf("expected dcverify to be invoked exactly once across Stages 2 and 3, got %d", got)
			}

			if suite.PRGate.Outcome != tc.wantOutcome {
				t.Fatalf("PRGate.Outcome = %q, want %q", suite.PRGate.Outcome, tc.wantOutcome)
			}
			if len(suite.Verify.Gaps) != tc.wantGaps || len(suite.PRGate.Findings) != tc.wantGaps {
				t.Fatalf("gap/finding count mismatch: verify=%d prgate=%d want=%d (verify=%+v prgate=%+v)",
					len(suite.Verify.Gaps), len(suite.PRGate.Findings), tc.wantGaps, suite.Verify.Gaps, suite.PRGate.Findings)
			}
			for i := range suite.Verify.Gaps {
				vg := suite.Verify.Gaps[i]
				pf := suite.PRGate.Findings[i]
				if vg.ID != pf.ID || vg.GapType != pf.GapType || vg.Path != pf.Path || vg.Line != pf.Line || vg.Blocking != pf.Blocking {
					t.Fatalf("finding[%d] mismatch: verify=%+v prgate=%+v", i, vg, pf)
				}
			}
		})
	}
}
