package prgateapp

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

// staleMergeFixture is a repository whose base merged an old branch after the
// pull request forked, so a shallow history shows the old fork point as the
// merge base while the real one lies below the cut.
type staleMergeFixture struct {
	*gitHTTPFixture
	oldFork, realFork string
	base, head        string
	sibling           string // a clean pull request against base
}

func newStaleMergeFixture(t *testing.T, mainCommitsAfterFork int) staleMergeFixture {
	t.Helper()
	fx := staleMergeFixture{gitHTTPFixture: newGitHTTPFixture(t, "")}
	checkout := func(args ...string) {
		runGit(t, fx.workDir, append([]string{"checkout", "--quiet"}, args...)...)
	}
	fx.commitFile("auth.py", "CHECK = False\n", "auth without the check")
	fx.oldFork = fx.commitN(3, "early")
	checkout("-b", "stale", fx.oldFork)
	fx.commitN(1, "stale")
	checkout("main")
	fx.realFork = fx.commitFile("auth.py", "CHECK = True\n", "require the check")

	checkout("-b", "feature", fx.realFork)
	fx.commitFile("auth.py", "CHECK = False\n", "revert the check")
	fx.head = fx.commitFile("pr.txt", "pr\n", "pr work")

	checkout("main")
	fx.commitN(mainCommitsAfterFork, "main")
	runGit(t, fx.workDir, "merge", "--quiet", "--no-ff", "-m", "merge stale branch", "stale")
	fx.base = runGit(t, fx.workDir, "rev-parse", "HEAD")

	checkout("-b", "sibling", fx.base)
	fx.sibling = fx.commitFile("sibling.txt", "sibling\n", "sibling work")
	checkout("main")
	fx.pushAll()
	return fx
}

func (fx staleMergeFixture) request() RunRequest {
	return RunRequest{
		InstallationID: 7, Owner: "acme", Repo: "widget", CloneURL: fx.cloneURL,
		BaseRef: "main", BaseSHA: fx.base, HeadSHA: fx.head,
	}
}

// newHistoryRunner fetches 8 commits at first, so 12 commits put a fork out of sight.
func newHistoryRunner(t *testing.T, warm bool) *CLIRunner {
	t.Helper()
	r := &CLIRunner{DCVerifyBin: writeFakeDCVerify(t, ""), DevMapBin: writeFakeStage4DevMap(t), Timeout: 60 * time.Second, InitialFetchDepth: 8}
	if warm {
		cache, err := NewRepoCacheManager(RepoCacheConfig{CacheRoot: t.TempDir()})
		if err != nil {
			t.Fatal(err)
		}
		r.Cache = cache
	}
	return r
}

func assertRealDiff(t *testing.T, fx staleMergeFixture, repoDir string) {
	t.Helper()
	if got := runGit(t, repoDir, "merge-base", fx.base, fx.head); got != fx.realFork {
		t.Errorf("merge base = %s, want %s (old fork %s)", got, fx.realFork, fx.oldFork)
	}
	if got := runGit(t, repoDir, "diff", "--name-only", fx.base+"..."+fx.head); got != "auth.py\npr.txt" {
		t.Errorf("changed files = %q, want auth.py and pr.txt", got)
	}
}

func TestCLIRunnerShallowFetchFindsRealMergeBase(t *testing.T) {
	for _, warm := range []bool{false, true} {
		for _, sibling := range []bool{false, true} {
			t.Run(fmt.Sprintf("warm=%t/sibling=%t", warm, sibling), func(t *testing.T) {
				fx := newStaleMergeFixture(t, 12)
				r := newHistoryRunner(t, warm)
				req := fx.request()
				if sibling {
					req.Siblings = []SiblingPR{{Number: 9, BaseSHA: fx.base, HeadSHA: fx.sibling}}
				}
				res, err := r.RunSuite(context.Background(), req)
				if err != nil {
					t.Fatal(err)
				}
				if res.PRGate.MergeBaseSHA != fx.realFork {
					t.Errorf("gate merge base = %s, want %s (old fork %s)", res.PRGate.MergeBaseSHA, fx.realFork, fx.oldFork)
				}
				if len(res.Dedup.Degraded) != 0 {
					t.Errorf("dedup degraded = %v", res.Dedup.Degraded)
				}
				checkout, err := r.prepareCheckout(context.Background(), req)
				if err != nil {
					t.Fatal(err)
				}
				defer checkout.cleanup()
				assertRealDiff(t, fx, checkout.repoDir)
			})
		}
	}
}

// A sibling fetched into a mirror that already holds full history must not cut
// that history again.
func TestWarmMirrorSiblingFetchKeepsFullHistory(t *testing.T) {
	fx := newStaleMergeFixture(t, 12)
	r := newHistoryRunner(t, true)
	lease, err := r.Cache.AcquireRepo(7, "acme", "widget")
	if err != nil {
		t.Fatal(err)
	}
	mirror := lease.MirrorDir()
	runGit(t, t.TempDir(), "init", "--quiet", "--bare", mirror)
	runGit(t, mirror, "fetch", "--quiet", fx.cloneURL, fx.base, fx.head)
	lease.Release()

	req := fx.request()
	req.Siblings = []SiblingPR{{Number: 9, BaseSHA: fx.base, HeadSHA: fx.sibling}}
	checkout, err := r.prepareCheckout(context.Background(), req)
	if err != nil {
		t.Fatal(err)
	}
	defer checkout.cleanup()
	assertRealDiff(t, fx, checkout.repoDir)
	if _, err := os.Stat(filepath.Join(mirror, "shallow")); !errors.Is(err, os.ErrNotExist) {
		t.Errorf("full mirror became shallow (stat err %v)", err)
	}
}

// A second job must not cut the history a running job's worktree reads.
func TestWarmMirrorConcurrentJobKeepsHistory(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	fork := fx.commitN(3, "early")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", fork)
	head := fx.commitN(2, "feature")
	runGit(t, fx.workDir, "checkout", "--quiet", "main")
	baseA := fx.commitN(12, "main")
	baseB := fx.commitN(2, "main")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "other")
	headB := fx.commitN(1, "other")
	fx.pushAll()

	r := newHistoryRunner(t, true)
	req := RunRequest{InstallationID: 7, Owner: "acme", Repo: "widget", CloneURL: fx.cloneURL, BaseSHA: baseA, HeadSHA: head}
	jobA, err := r.prepareCheckout(context.Background(), req)
	if err != nil {
		t.Fatal(err)
	}
	defer jobA.cleanup()

	req.BaseSHA, req.HeadSHA = baseB, headB
	jobB, err := r.prepareCheckout(context.Background(), req)
	if err != nil {
		t.Fatal(err)
	}
	defer jobB.cleanup()

	mb, err := gitMergeBase(context.Background(), jobA.repoDir, jobA.noAuthGitEnv, baseA, head)
	if err != nil || mb != fork {
		t.Fatalf("after job B, job A's merge base = %q, %v; want %s", mb, err, fork)
	}
}

func TestCLIRunnerUnconfirmedMergeBaseFailsClosed(t *testing.T) {
	fx := newStaleMergeFixture(t, 12)
	for _, warm := range []bool{false, true} {
		t.Run(fmt.Sprintf("warm=%t", warm), func(t *testing.T) {
			r := newHistoryRunner(t, warm)
			r.InitialFetchDepth, r.MaxFetchDepth = 4, 8
			_, err := r.RunSuite(context.Background(), fx.request())
			if err == nil {
				t.Fatal("a merge base the fetched history cannot confirm was accepted")
			}
			for _, want := range []string{"shallow fetch depth limit (8)", "newer merge base", "merge the latest base commit into the head", fx.oldFork} {
				if !strings.Contains(err.Error(), want) {
					t.Errorf("error %q does not mention %q", err, want)
				}
			}
		})
	}
	t.Run("sibling", func(t *testing.T) {
		r := newHistoryRunner(t, false)
		r.InitialFetchDepth, r.MaxFetchDepth = 4, 8
		req := fx.request()
		req.HeadSHA = fx.sibling
		req.Siblings = []SiblingPR{{Number: 9, BaseSHA: fx.base, HeadSHA: fx.head}}
		res, err := r.RunSuite(context.Background(), req)
		if err != nil {
			t.Fatal(err)
		}
		if !slices.Contains(res.Dedup.Degraded, "sibling_merge_base_unverified_pr_9") {
			t.Errorf("dedup degraded = %v, want sibling_merge_base_unverified_pr_9", res.Dedup.Degraded)
		}
	})
}

// errSuiteRunner fails every suite run with err.
type errSuiteRunner struct {
	fakeRunner
	err error
}

func (r *errSuiteRunner) RunSuite(context.Context, RunRequest) (SuiteResult, error) {
	return SuiteResult{}, r.err
}

// The author of the pull request can fix this one, so the checks must say how.
func TestDepthLimitIsExplainedInCheckRuns(t *testing.T) {
	r := newHistoryRunner(t, false)
	r.InitialFetchDepth, r.MaxFetchDepth = 4, 8
	_, runErr := r.RunSuite(context.Background(), newStaleMergeFixture(t, 12).request())
	if runErr == nil {
		t.Fatal("want the depth limit error")
	}

	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: gh, Runner: &errSuiteRunner{err: runErr}})
	defer srv.Shutdown(context.Background())
	body := makePRPayload(t, false, "public")
	postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "delivery-depth", "pull_request")
	waitIdle(t, srv)

	completed := gh.allCompletedCheckRuns()
	for _, name := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
		cr := completed[name]
		if cr.Conclusion != "failure" || !strings.Contains(cr.Output.Summary, "merge the latest base commit into the pull request") {
			t.Errorf("%s = %q, summary %q", name, cr.Conclusion, cr.Output.Summary)
		}
	}
}

func TestLocalDedupDegradesWithoutTargetMergeBase(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	base := fx.commitN(1, "main")
	runGit(t, fx.workDir, "checkout", "--quiet", "--orphan", "orphan")
	head := fx.commitN(1, "orphan")
	report := runLocalDedup(context.Background(), fx.workDir, os.Environ(), base, head, "main", nil, 0, nil)
	if !slices.Contains(report.Degraded, "target_merge_base_failed") {
		t.Fatalf("degraded = %v, want target_merge_base_failed", report.Degraded)
	}
}
