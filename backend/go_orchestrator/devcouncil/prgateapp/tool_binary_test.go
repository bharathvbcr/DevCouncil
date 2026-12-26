package prgateapp

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func writeExecutable(t *testing.T, path, body string) string {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
	return path
}

func TestResolveBinaryOutside(t *testing.T) {
	root, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	repo := filepath.Join(root, "repo")
	program := testsupport.ExecutableName("devmap")
	inside := writeExecutable(t, filepath.Join(repo, "bin", program), "#!/bin/sh\n")
	writeExecutable(t, filepath.Join(repo, program), "#!/bin/sh\n")
	writeExecutable(t, filepath.Join(repo, "bin", testsupport.ExecutableName("only-in-repo")), "#!/bin/sh\n")
	outside := writeExecutable(t, filepath.Join(root, "tools", program), "#!/bin/sh\n")
	link := func(name, target string) string {
		p := filepath.Join(root, name)
		if err := os.Symlink(target, p); err != nil {
			t.Fatal(err)
		}
		return p
	}
	intoRepo := link("into-repo", inside)
	toOutside := link("to-outside", outside)
	t.Setenv("PATH", filepath.Join(root, "tools")+string(os.PathListSeparator)+filepath.Join(repo, "bin"))

	for _, tc := range []struct {
		name, candidate, want string
	}{
		{"dot-relative path", "./devmap", ""},
		{"relative path", "bin/devmap", ""},
		{"parent-relative path", "../tools/devmap", ""},
		{"absolute path in the checkout", inside, ""},
		{"symlink into the checkout", intoRepo, ""},
		{"bare name found only in the checkout", "only-in-repo", ""},
		{"bare name not found", "no-such-tool", ""},
		{"missing absolute path", filepath.Join(root, "missing"), ""},
		{"empty", " ", ""},
		{"absolute path outside", outside, outside},
		{"symlink to a path outside", toOutside, outside},
		{"bare name found outside", "devmap", outside},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := resolveBinaryOutside(repo, tc.candidate)
			if got != tc.want || (err != nil) != (tc.want == "") {
				t.Fatalf("resolveBinaryOutside(%q) = %q, %v; want %q", tc.candidate, got, err, tc.want)
			}
		})
	}
}

// filepath.Rel cannot relate an absolute root to a relative candidate. That is
// not evidence that the candidate is outside.
func TestEnsurePathOutsideRefusesWhatItCannotPlace(t *testing.T) {
	if err := ensurePathOutside(t.TempDir(), "bin/devmap"); err == nil {
		t.Fatal("a relative candidate was accepted as outside an absolute root")
	}
}

// TestCLIRunnerNeverExecutesACheckoutBinary configures relative tool paths that
// name the operator's binaries from the server's directory and the pull
// request's own from the checkout.
func TestCLIRunnerNeverExecutesACheckoutBinary(t *testing.T) {
	marker := filepath.Join(t.TempDir(), "executed")
	planted := fmt.Sprintf("#!/bin/sh\necho \"$0\" >> '%s'\nexit 1\n", marker)

	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("main.go", "package main\n", "base")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "pr")
	for _, name := range []string{"bin/devmap", "bin/dcverify"} {
		writeExecutable(t, filepath.Join(fx.workDir, name), planted)
	}
	runGit(t, fx.workDir, "add", "bin")
	runGit(t, fx.workDir, "commit", "--quiet", "-m", "plant tools")
	headSHA := runGit(t, fx.workDir, "rev-parse", "HEAD")
	fx.pushAll()

	serverDir := t.TempDir()
	if err := os.Mkdir(filepath.Join(serverDir, "bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	for name, bin := range map[string]string{"devmap": writeFakeDevMap(t, ""), "dcverify": writeFakeDCVerify(t, "")} {
		if err := os.Symlink(bin, filepath.Join(serverDir, "bin", name)); err != nil {
			t.Fatal(err)
		}
	}
	t.Chdir(serverDir)

	req := RunRequest{
		Owner: "acme", Repo: "demo", CloneURL: fx.cloneURL,
		BaseRef: "main", BaseSHA: baseSHA, HeadSHA: headSHA, PullNumber: 5, EventType: "pull_request",
	}
	devmapRunner := &CLIRunner{DevMapBin: "./bin/devmap", BuildIndex: true, Timeout: time.Minute}
	for _, tc := range []struct {
		name string
		run  func(ctx context.Context) error
	}{
		{"RunSuite devmap", func(ctx context.Context) error {
			_, err := devmapRunner.RunSuite(ctx, req)
			return err
		}},
		{"RunSuite dcverify", func(ctx context.Context) error {
			_, err := (&CLIRunner{DCVerifyBin: "./bin/dcverify", Timeout: time.Minute}).RunSuite(ctx, req)
			return err
		}},
		{"RunDedupOnly", func(ctx context.Context) error {
			_, err := devmapRunner.RunDedupOnly(ctx, req)
			return err
		}},
		{"RunReviewSlice", func(ctx context.Context) error {
			_, err := devmapRunner.RunReviewSlice(ctx, req, devmap.SlicePROptions{Budget: 1000})
			return err
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.run(context.Background())
			if ran, readErr := os.ReadFile(marker); readErr == nil {
				t.Errorf("executed the pull request's own binary: %s", ran)
				_ = os.Remove(marker)
			}
			if err == nil || !strings.Contains(err.Error(), "refusing relative binary path") {
				t.Errorf("err = %v, want a refusal of the relative path", err)
			}
		})
	}
}

// A bare tool name is resolved on PATH and executed by absolute path. The
// deprecated DevCouncilBin is never executed, so a stale one changes nothing.
func TestCLIRunnerRunsABareToolNameFromPATH(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("main.go", "package main\n", "base")
	headSHA := fx.commitFile("main.go", "package main\n\nfunc main() {}\n", "head")
	fx.pushAll()

	counter := filepath.Join(t.TempDir(), "devmap-calls")
	t.Setenv("PATH", filepath.Dir(writeFakeDevMap(t, counter))+string(os.PathListSeparator)+os.Getenv("PATH"))
	if _, err := exec.LookPath("devmap"); err != nil {
		t.Fatal(err)
	}
	runner := &CLIRunner{DevCouncilBin: "./gone/devcouncil", DevMapBin: "devmap", DCVerifyBin: writeFakeDCVerify(t, ""), BuildIndex: true, Timeout: time.Minute}
	res, err := runner.RunSuite(context.Background(), RunRequest{
		Owner: "acme", Repo: "demo", CloneURL: fx.cloneURL, BaseRef: "main", BaseSHA: baseSHA, HeadSHA: headSHA,
	})
	if err != nil {
		t.Fatalf("RunSuite: %v", err)
	}
	if res.PRGateErr != nil || !res.PRGate.Blast.Complete {
		t.Fatalf("the devmap on PATH was not used: err=%v blast=%+v", res.PRGateErr, res.PRGate.Blast)
	}
	if calls, err := os.ReadFile(counter); err != nil || !strings.Contains(string(calls), "prgate-bundle") {
		t.Fatalf("devmap calls = %q, %v", calls, err)
	}
}

func TestToolVersionFollowsBareNameOnPath(t *testing.T) {
	testsupport.RequireShellFakes(t)
	dir := t.TempDir()
	bin := writeExecutable(t, filepath.Join(dir, "devmap"), "#!/bin/sh\n")
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	if found, err := exec.LookPath("devmap"); err != nil || found != bin {
		t.Fatalf("lookup found %q, %v", found, err)
	}
	r := &CLIRunner{DevMapBin: "devmap"}
	before := r.ToolVersion()
	writeExecutable(t, bin, "#!/bin/sh\n# upgraded\n")
	if after := r.ToolVersion(); after == before {
		t.Fatalf("version stayed %q after the binary was replaced", after)
	}
}
