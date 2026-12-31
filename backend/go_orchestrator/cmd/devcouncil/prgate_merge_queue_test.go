package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func runGitMQTest(t *testing.T, dir string, args ...string) string {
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
		t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

func TestParseSiblingRefs(t *testing.T) {
	got := parseSiblingRefs("pr-1, pr-2\npr-3\r\n pr-1 ", []string{"pr-4", "pr-2", ""})
	want := []string{"pr-1", "pr-2", "pr-3", "pr-4"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("parseSiblingRefs = %v, want %v", got, want)
	}
}

func TestStandaloneMergeTreeAndMergeQueuePlanEndToEnd(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	repo := t.TempDir()

	runGitMQTest(t, repo, "init", "-b", "main")
	if err := os.MkdirAll(filepath.Join(repo, "src"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "src/alpha.rs"), []byte("pub fn alpha() -> i32 { 1 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "src/beta.rs"), []byte("pub fn beta() -> i32 { 2 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "NOTES.txt"), []byte("line 1\nline 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitMQTest(t, repo, "add", ".")
	runGitMQTest(t, repo, "commit", "-m", "base")
	baseSHA := runGitMQTest(t, repo, "rev-parse", "HEAD")

	// Sibling branch edits beta.rs (disjoint CSR) + NOTES.txt line 1 (textual conflict).
	runGitMQTest(t, repo, "checkout", "-b", "sib-conflict", baseSHA)
	if err := os.WriteFile(filepath.Join(repo, "src/beta.rs"), []byte("pub fn beta() -> i32 { 20 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "NOTES.txt"), []byte("line 1 from sibling\nline 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitMQTest(t, repo, "add", ".")
	runGitMQTest(t, repo, "commit", "-m", "sib-conflict")

	// Target PR branch edits alpha.rs + NOTES.txt line 1.
	runGitMQTest(t, repo, "checkout", "-b", "pr-head", baseSHA)
	if err := os.WriteFile(filepath.Join(repo, "src/alpha.rs"), []byte("pub fn alpha() -> i32 { 10 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "NOTES.txt"), []byte("line 1 from head\nline 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitMQTest(t, repo, "add", ".")
	runGitMQTest(t, repo, "commit", "-m", "pr-head")
	headSHA := runGitMQTest(t, repo, "rev-parse", "HEAD")

	git, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	mtSummary, extConflicts, resolved, unresolved := runStandaloneMergeTree(ctx, repo, git, headSHA, []string{"sib-conflict"}, true)
	if mtSummary == nil || mtSummary.SiblingsChecked != 1 || mtSummary.ConflictCount != 1 {
		t.Fatalf("unexpected merge-tree summary: %+v", mtSummary)
	}
	if unresolved != 0 {
		t.Fatalf("unresolved = %d, want 0", unresolved)
	}
	if len(extConflicts) != 1 || !reflect.DeepEqual(extConflicts[0].Paths, []string{"NOTES.txt"}) {
		t.Fatalf("unexpected external conflicts: %+v", extConflicts)
	}

	plan, labels, err := runStandaloneMergeQueuePlan(ctx, repo, git, devmapBin, baseSHA, headSHA, resolved, extConflicts, 2*time.Minute)
	if err != nil {
		t.Fatalf("runStandaloneMergeQueuePlan failed: %v", err)
	}
	if plan == nil || plan.Status != "conflicts" || !plan.Verified {
		t.Fatalf("expected verified conflicts plan, got %+v", plan)
	}
	if len(plan.CompatibleBatches) != 2 {
		t.Fatalf("expected 2 compatible batches, got %+v", plan.CompatibleBatches)
	}
	if len(plan.ConflictMatrix) != 1 || !plan.ConflictMatrix[0].GitMergeTreeConflict {
		t.Fatalf("expected git_merge_tree_conflict=true in conflict_matrix, got %+v", plan.ConflictMatrix)
	}
	if !reflect.DeepEqual(plan.ConflictMatrix[0].MergeTreePaths, []string{"NOTES.txt"}) {
		t.Fatalf("expected merge_tree_paths=[NOTES.txt], got %v", plan.ConflictMatrix[0].MergeTreePaths)
	}

	// Verify prgate.Evaluate + RenderMarkdown includes merge-tree finding, merge-queue plan, and 1-by-N note.
	rep := prgate.Evaluate(prgate.EvalInput{
		Mode:                    "enforce",
		BaseSHA:                 baseSHA,
		HeadSHA:                 headSHA,
		MergeBaseSHA:            baseSHA,
		MergeTree:               mtSummary,
		MergeQueuePlan:          plan,
		MergeQueueLabels:        labels,
		MergeQueueExternalScope: "target_vs_siblings",
	})
	if rep.Outcome != prgate.OutcomeFailure && rep.Outcome != prgate.OutcomeError {
		t.Fatalf("expected failure/error outcome for merge-tree conflict, got %q", rep.Outcome)
	}
	md := prgate.RenderMarkdown(rep)
	for _, want := range []string{
		"#### Merge-Tree Collision Check",
		"#### DevMap Merge Queue Plan",
		"NOTES.txt",
		"1-by-N",
		"sibling-vs-sibling",
	} {
		if !strings.Contains(md, want) {
			t.Fatalf("expected markdown to contain %q, got:\n%s", want, md)
		}
	}
}

// setupSiblingRepo makes a base and a head commit that edits app.go, plus
// siblings: `clean` commits that change nothing, then one ref, "sib-conflict",
// that edits the same line as head. It returns the clean siblings' SHAs.
func setupSiblingRepo(t *testing.T, clean int) (repo, base, head string, cleanSHAs []string) {
	t.Helper()
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base = git("rev-parse", "HEAD")
	for i := range clean {
		cleanSHAs = append(cleanSHAs, git("commit-tree", base+"^{tree}", "-p", base, "-m", fmt.Sprintf("sibling %d", i)))
	}
	git("checkout", "-b", "sib-conflict")
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 3 }\n")
	git("commit", "-am", "conflicting sibling")
	git("checkout", "-b", "pr-head", base)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("commit", "-am", "head")
	return repo, base, git("rev-parse", "HEAD"), cleanSHAs
}

func runSiblingGate(t *testing.T, repo, base, head string, extra ...string) (prgate.Report, int) {
	t.Helper()
	args := append([]string{
		"pr-gate", "--repo", repo, "--base", base, "--head", head, "--mode", "enforce",
		"--devmap", makeFakeDevmapForPRGate(t, base, head),
		"--dcverify", makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify),
		"--format", "json",
	}, extra...)
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch(args)
	restoreErr()
	restoreOut()
	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("report json: %v\nstderr=%s\nstdout=%s", err, stderr.String(), stdout.String())
	}
	return rep, code
}

func mergeQueueCheckStatus(rep prgate.Report) string {
	for _, c := range rep.Checks {
		if c.Name == "merge_queue_plan" {
			return c.Status
		}
	}
	return ""
}

func TestPRGateMergeQueueUnresolvedSiblingFailsClosed(t *testing.T) {
	repo, base, head, _ := setupSiblingRepo(t, 0)
	rep, code := runSiblingGate(t, repo, base, head, "--merge-queue", "--sibling", "no-such-branch")
	if code != prgate.ExitError || rep.Outcome != prgate.OutcomeError {
		t.Fatalf("exit=%d outcome=%q, want %d/%q", code, rep.Outcome, prgate.ExitError, prgate.OutcomeError)
	}
	if got := mergeQueueCheckStatus(rep); got != "not_run" {
		t.Fatalf("merge_queue_plan check = %q, want not_run", got)
	}
	// The degraded entry only names DevMap; the author needs the actual cause.
	if len(rep.Notices) == 0 || rep.Notices[len(rep.Notices)-1].Code != "merge_queue_siblings_not_planned" || rep.Summary.Notices != len(rep.Notices) ||
		!strings.Contains(rep.Notices[len(rep.Notices)-1].Message, "1 unresolved, 0 over the limit of 31") {
		t.Fatalf("notices = %+v (summary %d), want the unplanned sibling count", rep.Notices, rep.Summary.Notices)
	}
	if md := prgate.RenderMarkdown(rep); !strings.Contains(md, "1 unresolved, 0 over the limit of 31") {
		t.Fatalf("markdown does not say why the plan is missing:\n%s", md)
	}
}

func TestPRGateSiblingChecksWithNothingToCompareSayTheyDidNotRun(t *testing.T) {
	repo, base, head, _ := setupSiblingRepo(t, 0)
	for name, extra := range map[string][]string{
		"queue without siblings": {"--merge-queue"},
		"tree without siblings":  {"--merge-tree"},
		"only the head itself":   {"--merge-queue", "--merge-tree", "--sibling", "pr-head", "--sibling", head},
	} {
		t.Run(name, func(t *testing.T) {
			rep, code := runSiblingGate(t, repo, base, head, extra...)
			if code != prgate.ExitPass {
				t.Fatalf("exit=%d, want 0: an empty queue is not a failure (degraded=%+v)", code, rep.Degraded)
			}
			if len(rep.Notices) == 0 || rep.Notices[len(rep.Notices)-1].Code != "no_sibling_to_compare" || rep.Summary.Notices != len(rep.Notices) {
				t.Fatalf("notices = %+v (summary %d), want no_sibling_to_compare", rep.Notices, rep.Summary.Notices)
			}
			if got := mergeQueueCheckStatus(rep); got != "" || rep.MergeTree != nil {
				t.Fatalf("a check that compared nothing was reported: queue=%q tree=%+v", got, rep.MergeTree)
			}
		})
	}
}

func TestPRGateMergeTreeChecksSiblingsPastThePlannerLimit(t *testing.T) {
	repo, base, head, clean := setupSiblingRepo(t, maxStandaloneSiblings)
	args := []string{"--merge-tree"}
	for _, sha := range append(clean, "sib-conflict") {
		args = append(args, "--sibling", sha)
	}
	rep, code := runSiblingGate(t, repo, base, head, args...)
	if code != prgate.ExitFail {
		t.Fatalf("exit=%d, want %d: the last sibling conflicts", code, prgate.ExitFail)
	}
	if rep.MergeTree == nil || rep.MergeTree.SiblingsChecked != maxStandaloneSiblings+1 || rep.MergeTree.ConflictCount != 1 {
		t.Fatalf("merge_tree = %+v", rep.MergeTree)
	}
}

func TestMergeTreeCountsOnlySiblingsItChecked(t *testing.T) {
	repo, base, head, clean := setupSiblingRepo(t, 1)
	rep, _ := runSiblingGate(t, repo, base, head, "--merge-tree", "--sibling", "no-such-branch", "--sibling", clean[0])
	if rep.MergeTree == nil || rep.MergeTree.SiblingsChecked != 1 || len(rep.MergeTree.Results) != 2 {
		t.Fatalf("merge_tree = %+v, want 1 checked of 2 results", rep.MergeTree)
	}
}

func TestAttachStandaloneSiblingChecksReportsPartialPlans(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	repo, base, head, clean := setupSiblingRepo(t, maxStandaloneSiblings)
	git, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name     string
		siblings []string
		wantErr  string
	}{
		{"one unresolved", []string{"sib-conflict", "no-such-branch"}, "1 unresolved, 0 over the limit"},
		{"one over the limit", append(append([]string{}, clean...), "sib-conflict"), "0 unresolved, 1 over the limit"},
		{"all planned", []string{"sib-conflict", "sib-conflict", head}, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
			defer cancel()
			var in prgate.EvalInput
			notice := attachStandaloneSiblingChecks(ctx, prGateEvalOptions{
				Root: repo, BaseSHA: base, DevmapFlag: devmapBin, Timeout: 2 * time.Minute,
				MergeTree: true, MergeQueue: true, Siblings: tc.siblings,
			}, git, head, &in)
			if tc.wantErr == "" && notice != nil {
				t.Fatalf("complete plan carries a notice: %+v", notice)
			}
			if tc.wantErr != "" && (notice == nil || !strings.Contains(notice.Message, tc.wantErr)) {
				t.Fatalf("notice = %+v, want %q", notice, tc.wantErr)
			}
			if in.MergeQueuePlan == nil {
				t.Fatalf("no plan for the siblings that could be planned: %v", in.MergeQueueErr)
			}
			if tc.wantErr == "" {
				if in.MergeQueueErr != nil || !in.MergeQueuePlan.Verified {
					t.Fatalf("complete plan: verified=%t err=%v", in.MergeQueuePlan.Verified, in.MergeQueueErr)
				}
				return
			}
			if in.MergeQueueErr == nil || !strings.Contains(in.MergeQueueErr.Error(), tc.wantErr) {
				t.Fatalf("err = %v, want %q", in.MergeQueueErr, tc.wantErr)
			}
			if strings.Contains(in.MergeQueueErr.Error(), "devmap merge-queue-plan") {
				t.Fatalf("planner itself failed: %v", in.MergeQueueErr)
			}
			if in.MergeQueuePlan.Verified || in.MergeQueuePlan.DegradedReason == "" {
				t.Fatalf("partial plan still reads as verified: %+v", in.MergeQueuePlan)
			}
		})
	}
}

// The base moved on after head branched and now edits the same line, so head
// merges into its merge base but not into the base itself.
func TestPRGateMergeQueuePlansAgainstBaseThatMovedOn(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	repo, mergeBase, head, clean := setupSiblingRepo(t, 1)
	runGitMQTest(t, repo, "checkout", "-b", "moved-base", mergeBase)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 4 }\n")
	runGitMQTest(t, repo, "commit", "-am", "base moves on")
	base := runGitMQTest(t, repo, "rev-parse", "HEAD")
	runGitMQTest(t, repo, "checkout", "pr-head")

	rep, _ := runSiblingGate(t, repo, base, head, "--devmap", devmapBin, "--merge-queue", "--sibling", clean[0])
	plan := rep.MergeQueuePlan
	if plan == nil || !plan.Verified || plan.Status != "conflicts" {
		t.Fatalf("plan = %+v, want verified conflicts", plan)
	}
	if len(plan.BaseConflicts) != 1 || plan.BaseConflicts[0].Target != head ||
		!reflect.DeepEqual(plan.BaseConflicts[0].Paths, []string{"app.go"}) {
		t.Fatalf("base_conflicts = %+v, want head on app.go", plan.BaseConflicts)
	}
	if len(plan.CompatibleBatches) != 1 || !reflect.DeepEqual(plan.CompatibleBatches[0].Targets, []string{clean[0]}) {
		t.Fatalf("compatible_batches = %+v, want only the sibling", plan.CompatibleBatches)
	}
	if got := mergeQueueCheckStatus(rep); got != "failed" {
		t.Fatalf("merge_queue_plan check = %q, want failed", got)
	}
}

// Head and sibling both start from the commit before the base's last one, and
// name app.go as it was called there.
func TestPRGateMergeQueueFollowsWhatTheBaseChanged(t *testing.T) {
	devmapBin := testsupport.Devmap(t)
	app := func(name string, first, last int) string {
		return fmt.Sprintf("package app\n\nfunc %s() int {\n\ta := %d\n\tb := 2\n\tc := 3\n\td := 4\n\te := 5\n\treturn a + b + c + d + e + %d\n}\n", name, first, last)
	}
	for name, tc := range map[string]struct {
		base       [][]string // git commands that make the base's last commit
		baseApp    string     // app.go in that commit, when it stays
		sibling    string     // app.go in the sibling
		status     string     // the merge_queue_plan check
		pair       bool
		siblingOld bool // the sibling conflicts with the base
	}{
		"the file was moved":               {base: [][]string{{"mv", "app.go", "moved.go"}}, sibling: app("Run", 1, 60), status: "failed", pair: true},
		"the file was moved to a folder":   {base: [][]string{{"mv", "app.go", "pkg/app.go"}}, sibling: app("Run", 1, 60), status: "failed", pair: true},
		"the function was renamed":         {baseApp: app("Start", 1, 6), sibling: app("Run", 1, 60), status: "failed", pair: true},
		"the lines were shifted":           {baseApp: strings.Replace(app("Run", 1, 6), "func Run", "func Early() int {\n\tx := 1\n\treturn x\n}\n\nfunc Run", 1), sibling: app("Run", 1, 60), status: "failed", pair: true},
		"the sibling edits something else": {base: [][]string{{"mv", "app.go", "moved.go"}}, status: "passed"},
		"the sibling is stale":             {baseApp: app("Run", 1, 7), sibling: app("Run", 1, 60), status: "failed", pair: true, siblingOld: true},
	} {
		t.Run(name, func(t *testing.T) {
			repo, git := setupPRGateRepo(t)
			writeRepoFile(t, repo, "app.go", app("Run", 1, 6))
			writeRepoFile(t, repo, "pkg/doc.go", "package pkg\n")
			git("add", ".")
			git("commit", "-m", "fork point")
			fork := git("rev-parse", "HEAD")
			git("checkout", "-b", "moved-on")
			for _, args := range tc.base {
				git(args...)
			}
			if tc.baseApp != "" {
				writeRepoFile(t, repo, "app.go", tc.baseApp)
			}
			git("commit", "-am", "base moves on")
			base := git("rev-parse", "HEAD")
			git("checkout", "-b", "sibling", fork)
			if tc.sibling != "" {
				writeRepoFile(t, repo, "app.go", tc.sibling)
			} else {
				writeRepoFile(t, repo, "pkg/doc.go", "package pkg\n\nfunc Doc() int { return 1 }\n")
			}
			git("commit", "-am", "sibling")
			sibling := git("rev-parse", "HEAD")
			git("checkout", "-b", "pr-head", fork)
			writeRepoFile(t, repo, "app.go", app("Run", 10, 6))
			git("commit", "-am", "head")
			head := git("rev-parse", "HEAD")

			rep, _ := runSiblingGate(t, repo, base, head, "--devmap", devmapBin, "--merge-queue", "--sibling", sibling)
			plan := rep.MergeQueuePlan
			if plan == nil || !plan.Verified {
				t.Fatalf("plan = %+v, want it verified", plan)
			}
			if got := mergeQueueCheckStatus(rep); got != tc.status {
				t.Errorf("merge_queue_plan check = %q, want %q (plan %+v)", got, tc.status, plan)
			}
			pair := slices.ContainsFunc(plan.ConflictMatrix, func(e devmap.MergeQueueConflictEdge) bool { return e.Relation == "same_csr_node" })
			if pair != tc.pair {
				t.Errorf("same_csr_node pair = %t, want %t: %+v", pair, tc.pair, plan.ConflictMatrix)
			}
			if tc.siblingOld != (len(plan.BaseConflicts) == 1 && plan.BaseConflicts[0].Target == sibling) {
				t.Errorf("base_conflicts = %+v, want the sibling there: %t", plan.BaseConflicts, tc.siblingOld)
			}
		})
	}
}

func TestAttachStandaloneSiblingChecksExpiredDeadlineFailsClosed(t *testing.T) {
	repo, base, head, _ := setupSiblingRepo(t, 0)
	git, err := proc.NewGitSession(repo)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	var in prgate.EvalInput
	attachStandaloneSiblingChecks(ctx, prGateEvalOptions{
		Root: repo, BaseSHA: base, Timeout: time.Minute, MergeQueue: true, Siblings: []string{"sib-conflict"},
	}, git, head, &in)
	if in.MergeQueueErr == nil {
		t.Fatal("a plan that never ran was not recorded")
	}
}
