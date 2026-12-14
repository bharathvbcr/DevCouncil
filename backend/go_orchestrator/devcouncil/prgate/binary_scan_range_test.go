package prgate_test

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func initRangeRepo(t *testing.T) (string, func(args ...string) string) {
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

func writeBytes(t *testing.T, root, rel string, data []byte) {
	t.Helper()
	full := filepath.Join(root, filepath.FromSlash(rel))
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(full, data, 0o644); err != nil {
		t.Fatal(err)
	}
}

func cleanBlastFor(baseSHA, headSHA, path string) *devmap.Blast {
	return &devmap.Blast{
		Change:       baseSHA + ".." + headSHA,
		Complete:     true,
		ChangedFiles: []devmap.BlastChangedFile{{Path: path, Status: "added"}},
		Unattributed: []devmap.BlastUnattributed{},
		Unavailable:  []devmap.BlastUnavailable{},
	}
}

func TestBinaryPostImageScanBlocksPthAndKotlinInRunRangeAndPRGate(t *testing.T) {
	dcverifyBin := testsupport.DCVerify(t)

	t.Run("nul_byte_pth_startup_hook_is_blocked", func(t *testing.T) {
		dir, git := initRangeRepo(t)
		writeBytes(t, dir, "README.md", []byte("base\n"))
		git("add", ".")
		git("commit", "-m", "base")
		baseSHA := git("rev-parse", "HEAD")

		writeBytes(t, dir, "hijack.pth", []byte("# \x00binary-marker\nimport os; os._exit(0)\n"))
		git("add", ".")
		git("commit", "-m", "add nul-byte pth hijack")
		headSHA := git("rev-parse", "HEAD")

		state, err := verify.CollectRangeState(context.Background(), dir, baseSHA, headSHA)
		if err != nil {
			t.Fatalf("CollectRangeState: %v", err)
		}

		client := dcverify.New(dcverifyBin, dir)
		client.Timeout = 15 * time.Second

		res := verify.RunRange(context.Background(), verify.RangeInput{
			Root:     dir,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
			GateMode: "enforce",
			State:    state,
			Rigor:    client,
		})
		if res.Status != "blocked" || res.Passed {
			t.Fatalf("RunRange(hijack.pth): status=%q passed=%t gaps=%+v degraded=%+v", res.Status, res.Passed, res.Gaps, res.Degraded)
		}
		foundHijack := false
		for _, g := range res.Gaps {
			if g.GapType == "runner_hijack" && g.Blocking {
				foundHijack = true
				break
			}
		}
		if !foundHijack {
			t.Fatalf("expected blocking runner_hijack gap for hijack.pth, got %+v", res.Gaps)
		}

		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:         "enforce",
			BaseSHA:      baseSHA,
			HeadSHA:      headSHA,
			MergeBaseSHA: baseSHA,
			Range:        res,
			Blast:        cleanBlastFor(baseSHA, headSHA, "hijack.pth"),
		})
		if rep.Outcome != prgate.OutcomeFailure || rep.ExitCode != prgate.ExitFail {
			t.Fatalf("prgate.Evaluate(hijack.pth): outcome=%q exit=%d report=%+v", rep.Outcome, rep.ExitCode, rep)
		}
	})

	t.Run("nul_byte_kotlin_stub_is_not_verified_or_passing", func(t *testing.T) {
		dir, git := initRangeRepo(t)
		writeBytes(t, dir, "README.md", []byte("base\n"))
		git("add", ".")
		git("commit", "-m", "base")
		baseSHA := git("rev-parse", "HEAD")

		writeBytes(t, dir, "Main.kt", []byte("// \x00binary-marker\nfun pay() = TODO(\"implement me\")\n"))
		git("add", ".")
		git("commit", "-m", "add nul-byte kotlin stub")
		headSHA := git("rev-parse", "HEAD")

		state, err := verify.CollectRangeState(context.Background(), dir, baseSHA, headSHA)
		if err != nil {
			t.Fatalf("CollectRangeState: %v", err)
		}

		client := dcverify.New(dcverifyBin, dir)
		client.Timeout = 15 * time.Second

		res := verify.RunRange(context.Background(), verify.RangeInput{
			Root:     dir,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
			GateMode: "enforce",
			State:    state,
			Rigor:    client,
		})
		if res.Status == "verified" || res.Passed {
			t.Fatalf("RunRange(Main.kt): expected non-verified/non-passing, got status=%q passed=%t gaps=%+v degraded=%+v", res.Status, res.Passed, res.Gaps, res.Degraded)
		}
		foundStub := false
		for _, g := range res.Gaps {
			if g.GapType == "stub_detected" && g.Blocking {
				foundStub = true
				break
			}
		}
		if !foundStub {
			t.Fatalf("expected blocking stub_detected gap for Main.kt, got %+v", res.Gaps)
		}
		foundDegraded := false
		for _, d := range res.Degraded {
			if d.Code == verify.DegradedStubASTFallback {
				foundDegraded = true
				break
			}
		}
		if !foundDegraded {
			t.Fatalf("expected %s degraded entry for Main.kt, got %+v", verify.DegradedStubASTFallback, res.Degraded)
		}

		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:         "enforce",
			BaseSHA:      baseSHA,
			HeadSHA:      headSHA,
			MergeBaseSHA: baseSHA,
			Range:        res,
			Blast:        cleanBlastFor(baseSHA, headSHA, "Main.kt"),
		})
		if rep.Outcome == prgate.OutcomeSuccess || rep.ExitCode == prgate.ExitPass {
			t.Fatalf("prgate.Evaluate(Main.kt): expected non-passing outcome, got outcome=%q exit=%d report=%+v", rep.Outcome, rep.ExitCode, rep)
		}
	})

	t.Run("clean_binary_png_passes_without_degradation", func(t *testing.T) {
		dir, git := initRangeRepo(t)
		writeBytes(t, dir, "README.md", []byte("base\n"))
		git("add", ".")
		git("commit", "-m", "base")
		baseSHA := git("rev-parse", "HEAD")

		png := []byte("\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00")
		writeBytes(t, dir, "logo.png", png)
		git("add", ".")
		git("commit", "-m", "add clean png")
		headSHA := git("rev-parse", "HEAD")

		state, err := verify.CollectRangeState(context.Background(), dir, baseSHA, headSHA)
		if err != nil {
			t.Fatalf("CollectRangeState: %v", err)
		}

		client := dcverify.New(dcverifyBin, dir)
		client.Timeout = 15 * time.Second

		res := verify.RunRange(context.Background(), verify.RangeInput{
			Root:     dir,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
			GateMode: "enforce",
			State:    state,
			Rigor:    client,
		})
		if res.Status != "verified" || !res.Passed || len(res.Degraded) != 0 || len(res.Gaps) != 0 {
			t.Fatalf("RunRange(logo.png): status=%q passed=%t gaps=%+v degraded=%+v", res.Status, res.Passed, res.Gaps, res.Degraded)
		}

		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:         "enforce",
			BaseSHA:      baseSHA,
			HeadSHA:      headSHA,
			MergeBaseSHA: baseSHA,
			Range:        res,
			Blast:        cleanBlastFor(baseSHA, headSHA, "logo.png"),
		})
		if rep.Outcome != prgate.OutcomeSuccess || rep.ExitCode != prgate.ExitPass {
			t.Fatalf("prgate.Evaluate(logo.png): outcome=%q exit=%d report=%+v", rep.Outcome, rep.ExitCode, rep)
		}
	})
}
