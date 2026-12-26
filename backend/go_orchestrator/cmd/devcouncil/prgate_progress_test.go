package main

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"maps"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

const progressMarkerPrefix = "<!-- devcouncil:pr-gate-progress"

// fakePRGateGitHub is a pull request on GitHub: its head, its comments, and
// every write made to it, in order.
type fakePRGateGitHub struct {
	*httptest.Server

	mu             sync.Mutex
	head           string
	comments       map[int64]string // issue comments, all by the bot
	reviewComments []map[string]any // inline comments the bot has posted
	bodies         []string         // every comment body, in the order written
	writes         []string         // "comment", "edit:ID", "review", "status:STATE:SHA"
	statusTargets  []string         // the link of each status
	requests       int
	reviews        []prgate.PullRequestReviewRequest

	// before may answer a request itself, by returning true.
	before func(w http.ResponseWriter, r *http.Request, body string) bool
	// onBody sees each comment body after it is stored.
	onBody func(body string)
}

func newFakePRGateGitHub(t *testing.T, head string) *fakePRGateGitHub {
	t.Helper()
	gh := &fakePRGateGitHub{head: head, comments: map[int64]string{}}
	gh.Server = httptest.NewServer(http.HandlerFunc(gh.serve))
	t.Cleanup(gh.Close)
	return gh
}

func (gh *fakePRGateGitHub) serve(w http.ResponseWriter, r *http.Request) {
	raw, _ := io.ReadAll(r.Body)
	var comment struct {
		Body string `json:"body"`
	}
	_ = json.Unmarshal(raw, &comment)

	gh.mu.Lock()
	gh.requests++
	before := gh.before
	gh.mu.Unlock()
	if before != nil && before(w, r, comment.Body) {
		return
	}

	gh.mu.Lock()
	stored := false
	w.Header().Set("Content-Type", "application/json")
	switch path := r.URL.Path; {
	case r.Method == http.MethodGet && path == "/repos/o/r/pulls/7":
		_, _ = fmt.Fprintf(w, `{"number":7,"state":"open","head":{"sha":%q,"repo":{"id":100}},"base":{"sha":%q,"repo":{"id":100}}}`, gh.head, gh.head)
	case r.Method == http.MethodGet && path == "/repos/o/r/pulls/7/comments":
		_ = json.NewEncoder(w).Encode(append([]map[string]any{}, gh.reviewComments...))
	case r.Method == http.MethodGet && path == "/repos/o/r/issues/7/comments":
		list := []map[string]any{}
		for _, id := range slices.Sorted(maps.Keys(gh.comments)) {
			list = append(list, map[string]any{"id": id, "body": gh.comments[id], "user": map[string]string{"login": "github-actions[bot]", "type": "Bot"}})
		}
		_ = json.NewEncoder(w).Encode(list)
	case r.Method == http.MethodPost && path == "/repos/o/r/issues/7/comments":
		id := int64(len(gh.comments) + 1)
		gh.comments[id] = comment.Body
		gh.writes = append(gh.writes, "comment")
		stored = true
		w.WriteHeader(http.StatusCreated)
		_, _ = fmt.Fprintf(w, `{"id":%d}`, id)
	case r.Method == http.MethodGet && strings.HasPrefix(path, "/repos/o/r/issues/comments/"):
		id, _ := strconv.ParseInt(filepath.Base(path), 10, 64)
		body, ok := gh.comments[id]
		if !ok {
			w.WriteHeader(http.StatusNotFound)
			break
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"id": id, "body": body})
	case r.Method == http.MethodPatch && strings.HasPrefix(path, "/repos/o/r/issues/comments/"):
		id, _ := strconv.ParseInt(filepath.Base(path), 10, 64)
		if _, ok := gh.comments[id]; !ok {
			w.WriteHeader(http.StatusNotFound)
			break
		}
		gh.comments[id] = comment.Body
		gh.writes = append(gh.writes, "edit:"+strconv.FormatInt(id, 10))
		stored = true
		_, _ = w.Write([]byte(`{}`))
	case r.Method == http.MethodPost && path == "/repos/o/r/pulls/7/reviews":
		var req prgate.PullRequestReviewRequest
		_ = json.Unmarshal(raw, &req)
		gh.reviews = append(gh.reviews, req)
		gh.writes = append(gh.writes, "review")
		_, _ = w.Write([]byte(`{"id":99}`))
	case r.Method == http.MethodPost && strings.HasPrefix(path, "/repos/o/r/statuses/"):
		var status struct {
			State     string `json:"state"`
			TargetURL string `json:"target_url"`
		}
		_ = json.Unmarshal(raw, &status)
		gh.writes = append(gh.writes, "status:"+status.State+":"+filepath.Base(path))
		gh.statusTargets = append(gh.statusTargets, status.TargetURL)
		w.WriteHeader(http.StatusCreated)
	default:
		w.WriteHeader(http.StatusTeapot)
		gh.writes = append(gh.writes, "unexpected "+r.Method+" "+path)
	}
	if stored {
		gh.bodies = append(gh.bodies, comment.Body)
	}
	onBody := gh.onBody
	gh.mu.Unlock()
	if stored && onBody != nil {
		onBody(comment.Body)
	}
}

// snapshot returns copies of the comments, the bodies and the writes.
func (gh *fakePRGateGitHub) snapshot() (map[int64]string, []string, []string) {
	gh.mu.Lock()
	defer gh.mu.Unlock()
	return maps.Clone(gh.comments), slices.Clone(gh.bodies), slices.Clone(gh.writes)
}

func (gh *fakePRGateGitHub) statuses() []string {
	_, _, writes := gh.snapshot()
	return slices.DeleteFunc(writes, func(w string) bool { return !strings.HasPrefix(w, "status:") })
}

// prGateProgressRun is one same-repository pull request to run the action on.
type prGateProgressRun struct {
	t      *testing.T
	repo   string
	base   string
	head   string
	binDir string
	flag   string // a file that tells the fake manvi to finish
	outDir string
	ghOut  string
}

func newPRGateProgressRun(t *testing.T, dcverifyReply string) *prGateProgressRun {
	t.Helper()
	testsupport.RequireShellFakes(t)
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	t.Setenv("GITHUB_TOKEN", "test-token")
	t.Setenv("GITHUB_SERVER_URL", "https://github.com")
	t.Setenv("GITHUB_RUN_ID", "4242")
	t.Setenv("GITHUB_EVENT_PATH", "")
	t.Setenv("GITHUB_STEP_SUMMARY", "")
	t.Setenv("RUNNER_TEMP", t.TempDir())
	t.Setenv(prGateReviewTimeoutEnv, "")
	return &prGateProgressRun{
		t: t, repo: repo, base: base, head: head,
		binDir: makeFakeBinDirForPRGateAction(t, base, head, dcverifyReply),
		flag:   filepath.Join(t.TempDir(), "finish"),
	}
}

// fakeManviCLI starts a shell script that stands in for manvi. Like the real one
// it prints its help for `review --help`, and exits 1 on a flag that the help does
// not list or on a MANVI_ variable that it does not know. It knows the paths of the
// other binaries and what the help names.
func fakeManviCLI(help string) string {
	return `#!/bin/sh
manvi_help() { cat <<'HELP'
` + help + `
HELP
}
manvi_lists() { manvi_help | grep -q "^  $1 "; }
manvi_check() {
  shift
  while [ $# -gt 0 ]; do
    manvi_lists "$1" || { echo "flag provided but not defined: $1" >&2; exit 1; }
    case "$1" in --json|--refresh-devmap-index) shift ;; *) shift 2 ;; esac
  done
  for name in $(env | sed -n 's/^\(MANVI_[A-Za-z0-9_]*\)=.*/\1/p'); do
    case "$name" in *_BINARY) continue ;; esac
    manvi_lists "$name" || { echo "manvi: flags: unknown MANVI_ environment variable(s): $name" >&2; exit 1; }
  done
}
if [ "$*" = "review --help" ]; then manvi_help; exit 0; fi
manvi_check "$@"
`
}

// The help of the old Manvi mentions the newer names, but does not have them.
const (
	oldManviHelp = `Usage:
  manvi review --base SHA [--head SHA] [flags]

Flags:
  --checkout PATH            Git checkout to review
  --base SHA                 Base commit
  --head SHA                 Head commit
  --allow-egress CLASS       Consent, whatever the --repo or --pr
  --lappi-timeout D          Not the same as --timeout D
  --refresh-devmap-index     Refresh the index
  --json                     Emit JSON`
	newManviHelp = oldManviHelp + `
  --repo OWNER/NAME          Repository
  --pr N                     Pull request number
  --title TEXT               Pull request title
  --description TEXT         Pull request description
  --timeout D                Overall review timeout

Environment:
  MANVI_REVIEW_PROGRESS_FILE  Absolute path of a file to append progress to`
)

var (
	oldManviCLI = fakeManviCLI(oldManviHelp)
	newManviCLI = fakeManviCLI(newManviHelp)
)

// manvi installs a fake manvi that runs prelude, waits for the flag file when
// wait is set (ten seconds at most), then prints reply and exits.
func (run *prGateProgressRun) manvi(prelude string, wait bool, reply string, exitCode int) {
	run.t.Helper()
	run.manviCLI(newManviCLI, prelude, wait, reply, exitCode)
}

func (run *prGateProgressRun) manviCLI(cli, prelude string, wait bool, reply string, exitCode int) {
	run.t.Helper()
	script := cli + prelude + "\n"
	if wait {
		script += "i=0\nwhile [ ! -e '" + run.flag + "' ] && [ $i -lt 1000 ]; do sleep 0.01; i=$((i+1)); done\n"
	}
	script += "cat <<'JSON'\n" + reply + "\nJSON\nexit " + strconv.Itoa(exitCode) + "\n"
	if err := os.WriteFile(filepath.Join(run.binDir, "manvi"), []byte(script), 0o755); err != nil { // #nosec G306 -- test executable
		run.t.Fatal(err)
	}
}

func (run *prGateProgressRun) finishManvi() {
	if err := os.WriteFile(run.flag, nil, 0o600); err != nil {
		run.t.Error(err)
	}
}

func (run *prGateProgressRun) action(gh *fakePRGateGitHub, style, reviewMode string, extra ...string) int {
	run.t.Helper()
	run.t.Setenv(prGateProgressEnv, style)
	run.outDir = run.t.TempDir()
	run.ghOut = filepath.Join(run.t.TempDir(), "gh-output")
	run.t.Setenv("GITHUB_OUTPUT", run.ghOut)
	stdout, restoreOut := swapStdout(run.t)
	stderr, restoreErr := swapStderr(run.t)
	code := runPRGateAction(append([]string{
		"--mode", "enforce", "--review-mode", reviewMode,
		"--repo", run.repo, "--workspace", run.repo, "--bin-dir", run.binDir,
		"--base", run.base, "--head", run.head, "--out-dir", run.outDir,
		"--github-repository", "o/r", "--github-repo-id", "100", "--pr-head-repo-id", "100",
		"--pr-number", "7", "--github-api-base", gh.URL,
	}, extra...))
	restoreErr()
	restoreOut()
	run.t.Logf("exit %d\nstdout:\n%s\nstderr:\n%s", code, stdout.String(), stderr.String())
	return code
}

// fastPRGateProgress shortens every wait, so a hanging GitHub costs a test little.
func fastPRGateProgress(t *testing.T) {
	t.Helper()
	saved := prGateProgressTiming
	t.Cleanup(func() { prGateProgressTiming = saved })
	prGateProgressTiming = prGateProgressLimits{
		minInterval: time.Millisecond, writeTimeout: 5 * time.Second, headCheck: 5 * time.Second,
		earlyExit: 5 * time.Second, earlyExitDrain: 2 * time.Second, pollEvery: 5 * time.Millisecond,
	}
}

func cleanManviReply(head string) string {
	return `{"reviewed_head_sha":"` + head + `","summary":"Looked at everything.","review_record":{"findings":[]},"files_reviewed":["app.go"],"verdict":{"recommendation":"no_concerns_found"}}`
}

func TestPRGateProgressTimingStaysWithinItsPromises(t *testing.T) {
	limits := prGateProgressTiming
	if total := limits.writeTimeout + limits.headCheck; total >= 10*time.Second {
		t.Fatalf("a hanging GitHub can delay the result by %s, want under 10s", total)
	}
	// A cancelled job gets SIGINT, then SIGTERM 7.5s later.
	if limits.earlyExit > 7*time.Second || limits.earlyExitDrain >= limits.earlyExit {
		t.Fatalf("an early exit may take %s with %s of it waiting", limits.earlyExit, limits.earlyExitDrain)
	}
}

func TestPRGateProgressEditsOneCommentInPlaceUntilTheResult(t *testing.T) {
	fastPRGateProgress(t)
	run := newPRGateProgressRun(t, e2eCleanDCVerify)
	run.manvi(`printf '%s\n' '{"schema":"manvi.review_progress/v1","phase":"reviewing","reviewers_done":1,"reviewers_total":2,"findings":3}' >> "$MANVI_REVIEW_PROGRESS_FILE"`,
		true, `{"reviewed_head_sha":"`+run.head+`","summary":"Two problems.",
"review_record":{"findings":[{"severity":"blocker","resolution":"open"},{"severity":"nit","resolution":"open"},{"severity":"major","resolution":"contested"}]},
"comments":[{"path":"app.go","line":2,"severity":"blocker","body":"**[security · blocker]** Wrong value @someone"}],
"files_reviewed":["app.go"],"files_omitted":[{"path":"big.go"}],"unanchored_findings":["F2"],"degraded":[{"code":"response_format_dropped"}]}`, 10)
	gh := newFakePRGateGitHub(t, run.head)
	// The comment of an earlier commit, which this run must take over.
	gh.comments[1] = prgate.StickyMarker + "\n### DevCouncil PR Gate: Passed\n"
	gh.onBody = func(body string) {
		if strings.Contains(body, "reviewer 1 of 2 done, 3 finding(s) so far") && strings.Contains(body, "Static checks only, not the final result: Passed") {
			run.finishManvi()
		}
	}

	if code := run.action(gh, "animated", "manvi-review"); code != prgate.ExitFail {
		t.Fatalf("exit = %d, want %d", code, prgate.ExitFail)
	}
	comments, bodies, writes := gh.snapshot()
	if len(comments) != 1 {
		t.Fatalf("comments = %d, want 1", len(comments))
	}
	if _, err := os.Stat(run.flag); err != nil {
		t.Fatalf("Manvi's progress never reached the comment; bodies:\n%s", strings.Join(bodies, "\n=====\n"))
	}
	edits := 0
	for edits < len(writes) && writes[edits] == "edit:1" {
		edits++
	}
	if want := []string{"review", "status:failure:" + run.head}; edits < 3 || !slices.Equal(writes[edits:], want) {
		t.Fatalf("writes = %v, want several edits of comment 1, then %v", writes, want)
	}
	for i, body := range bodies {
		marker, working := prgate.ParseProgressMarker(body)
		if last := i == len(bodies)-1; working == last {
			t.Fatalf("body %d of %d: progress marker present = %v\n%s", i+1, len(bodies), working, body)
		}
		if working && (marker.HeadSHA != run.head || marker.RunID != "4242" || !strings.Contains(body, "<picture>") ||
			!strings.Contains(body, "https://github.com/o/r/actions/runs/4242")) {
			t.Fatalf("progress body %d is not about this run:\n%s", i+1, body)
		}
	}
	final := comments[1]
	for _, want := range []string{
		prgate.StickyMarker + "\n### DevCouncil PR Gate: Blocked\n",
		"#### Agent review\n",
		"**Recommendation:** Changes required",
		"1 blocker, 0 major, 0 minor, 1 nit",
		"1 reviewed, 1 not reviewed or only in part",
		"1 finding(s) could not be placed",
		"**Degraded:**",
	} {
		if !strings.Contains(final, want) {
			t.Fatalf("final comment is missing %q:\n%s", want, final)
		}
	}
	if strings.Contains(final, progressMarkerPrefix) || strings.Contains(final, "Wrong value") {
		t.Fatalf("final comment has a progress marker or model text:\n%s", final)
	}
	if onDisk := mustReadFile(t, filepath.Join(run.outDir, "pr-gate.md")); prgate.AppendResultMarker(onDisk, run.head, "4242") != final {
		t.Fatalf("pr-gate.md differs from the comment:\n%s", onDisk)
	}
	// The inline text went through the shared rendering and sanitizing.
	inline := gh.reviews[0].Comments[0].Body
	if strings.Contains(inline, "**[security") || !strings.Contains(inline, "`@someone`") || !strings.Contains(inline, "**Blocker**") {
		t.Fatalf("inline comment was not rendered by the shared code: %q", inline)
	}
}

func TestPRGateProgressGateOnly(t *testing.T) {
	fastPRGateProgress(t)
	run := newPRGateProgressRun(t, e2eCleanDCVerify)
	gh := newFakePRGateGitHub(t, run.head)
	if code := run.action(gh, "text", "gate-only"); code != prgate.ExitPass {
		t.Fatalf("exit = %d", code)
	}
	comments, bodies, writes := gh.snapshot()
	if len(comments) != 1 || strings.Contains(comments[1], progressMarkerPrefix) || !strings.Contains(comments[1], "DevCouncil PR Gate: Passed") {
		t.Fatalf("comments = %v", comments)
	}
	if writes[0] != "comment" || writes[len(writes)-1] != "status:success:"+run.head {
		t.Fatalf("writes = %v", writes)
	}
	if first := bodies[0]; len(bodies) > 1 && (strings.Contains(first, "<picture>") || strings.Contains(first, "Agent review")) {
		t.Fatalf("text progress of a run without an agent review:\n%s", first)
	}
}

// TestPRGateProgressFailuresChangeNothing breaks everything that only progress
// asks of GitHub, in each way it can break, and compares with a run without it.
func TestPRGateProgressFailuresChangeNothing(t *testing.T) {
	type result struct {
		code     int
		output   string
		comment  string
		reviews  int
		statuses []string
	}
	execute := func(t *testing.T, style string, before func(run *prGateProgressRun) func(http.ResponseWriter, *http.Request, string) bool) result {
		fastPRGateProgress(t)
		prGateProgressTiming.writeTimeout = 250 * time.Millisecond
		prGateProgressTiming.headCheck = 50 * time.Millisecond
		run := newPRGateProgressRun(t, e2eCleanDCVerify)
		run.manvi("sleep 0.05; : > '"+run.flag+"'", false, `{"reviewed_head_sha":"`+run.head+`","summary":"Fix this.","comments":[{"path":"app.go","line":2,"severity":"blocker","body":"Wrong value"}]}`, 10)
		gh := newFakePRGateGitHub(t, run.head)
		if before != nil {
			gh.before = before(run)
		}
		code := run.action(gh, style, "manvi-review")
		comments, _, _ := gh.snapshot()
		if len(comments) != 1 {
			t.Fatalf("comments = %d, want 1", len(comments))
		}
		clean := strings.NewReplacer(run.outDir, "OUT", run.head, "HEAD", run.head[:12], "HEAD12").Replace
		var statuses []string
		for _, s := range gh.statuses() {
			statuses = append(statuses, clean(s))
		}
		return result{code, clean(mustReadFile(t, run.ghOut)), clean(comments[1]), len(gh.reviews), statuses}
	}
	var want result
	t.Run("off", func(t *testing.T) {
		want = execute(t, "off", nil)
		if want.code != prgate.ExitFail || !slices.Equal(want.statuses, []string{"status:failure:HEAD"}) || want.reviews != 1 {
			t.Fatalf("baseline = %+v", want)
		}
	})

	respond500 := func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(http.StatusInternalServerError) }
	hang := func(_ http.ResponseWriter, r *http.Request) { <-r.Context().Done() }
	isPull := func(r *http.Request) bool { return r.URL.Path == "/repos/o/r/pulls/7" }
	for _, how := range []struct {
		name string
		fail func(http.ResponseWriter, *http.Request)
	}{{"500", respond500}, {"hang", hang}} {
		for _, what := range []struct {
			name string
			hits func(run *prGateProgressRun, r *http.Request, body string) bool
		}{
			{"head check", func(_ *prGateProgressRun, r *http.Request, _ string) bool { return isPull(r) }},
			{"comment write", func(_ *prGateProgressRun, _ *http.Request, body string) bool {
				return strings.Contains(body, progressMarkerPrefix)
			}},
			{"comment list", func(run *prGateProgressRun, r *http.Request, _ string) bool {
				// Only progress lists comments before the review has finished.
				_, err := os.Stat(run.flag)
				return err != nil && r.Method == http.MethodGet && strings.HasSuffix(r.URL.Path, "/issues/7/comments")
			}},
		} {
			t.Run(what.name+" "+how.name, func(t *testing.T) {
				var hits int
				var mu sync.Mutex
				got := execute(t, "animated", func(run *prGateProgressRun) func(http.ResponseWriter, *http.Request, string) bool {
					return func(w http.ResponseWriter, r *http.Request, body string) bool {
						if !what.hits(run, r, body) {
							return false
						}
						mu.Lock()
						hits++
						mu.Unlock()
						how.fail(w, r)
						return true
					}
				})
				if hits == 0 {
					t.Fatal("the failure was never triggered")
				}
				if got.code != want.code || got.output != want.output || got.comment != want.comment ||
					got.reviews != want.reviews || !slices.Equal(got.statuses, want.statuses) {
					t.Fatalf("with failing progress:\n%+v\nwithout progress:\n%+v", got, want)
				}
			})
		}
	}
}

func TestPRGateProgressSendsNothingUnlessItMayWrite(t *testing.T) {
	fastPRGateProgress(t)
	for _, tc := range []struct {
		name  string
		style string
		extra []string
	}{
		{"fork", "animated", []string{"--pr-head-repo-id", "999"}},
		{"no comments wanted", "animated", []string{"--post-comment", "false", "--post-status", "false"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			run := newPRGateProgressRun(t, e2eCleanDCVerify)
			gh := newFakePRGateGitHub(t, run.head)
			if code := run.action(gh, tc.style, "gate-only", tc.extra...); code != prgate.ExitPass {
				t.Fatalf("exit = %d", code)
			}
			if gh.requests != 0 {
				t.Fatalf("%d requests to GitHub, want none", gh.requests)
			}
		})
	}
	for _, style := range []string{"off", "sparkly"} {
		t.Run("style "+strconv.Quote(style), func(t *testing.T) {
			run := newPRGateProgressRun(t, e2eCleanDCVerify)
			gh := newFakePRGateGitHub(t, run.head)
			if code := run.action(gh, style, "gate-only"); code != prgate.ExitPass {
				t.Fatalf("exit = %d", code)
			}
			if _, _, writes := gh.snapshot(); !slices.Equal(writes, []string{"comment", "status:success:" + run.head}) || gh.requests != 3 {
				t.Fatalf("%d requests, writes = %v; want only the result", gh.requests, writes)
			}
		})
	}
}

func TestPRGateProgressLeavesTheCommentToANewerCommit(t *testing.T) {
	fastPRGateProgress(t)
	newer := strings.Repeat("d", 40)

	t.Run("moved before the start", func(t *testing.T) {
		run := newPRGateProgressRun(t, e2eCleanDCVerify)
		gh := newFakePRGateGitHub(t, newer)
		if code := run.action(gh, "animated", "gate-only"); code != prgate.ExitPass {
			t.Fatalf("exit = %d", code)
		}
		if _, _, writes := gh.snapshot(); !slices.Equal(writes, []string{"status:success:" + run.head}) {
			t.Fatalf("writes = %v, want only the status of our own commit", writes)
		}
	})

	t.Run("moved during the review", func(t *testing.T) {
		run := newPRGateProgressRun(t, e2eCleanDCVerify)
		run.manvi("", true, cleanManviReply(run.head), 0)
		gh := newFakePRGateGitHub(t, run.head)
		const theirs = prgate.StickyMarker + "\nthe newer run's comment"
		gh.onBody = func(body string) {
			if strings.Contains(body, "**Agent review**") {
				gh.mu.Lock()
				gh.head, gh.comments[1] = newer, theirs
				gh.mu.Unlock()
				run.finishManvi()
			}
		}
		if code := run.action(gh, "animated", "manvi-review"); code != prgate.ExitPass {
			t.Fatalf("exit = %d", code)
		}
		comments, _, writes := gh.snapshot()
		if len(comments) != 1 || comments[1] != theirs {
			t.Fatalf("comments = %v, want the newer run's untouched", comments)
		}
		if writes[len(writes)-1] != "status:success:"+run.head {
			t.Fatalf("writes = %v, want our own status last", writes)
		}
	})
}

func wantIncomplete(t *testing.T, body, head string) {
	t.Helper()
	marker, ok := prgate.ParseProgressMarker(body)
	if !ok || marker.Kind != prgate.ProgressIncomplete || marker.HeadSHA != head {
		t.Fatalf("comment does not say that the review did not finish:\n%s", body)
	}
	if !strings.Contains(body, "This is not a pass") || strings.Contains(body, "### DevCouncil PR Gate:") || strings.Contains(body, "<picture>") {
		t.Fatalf("an unfinished review could be read as a result:\n%s", body)
	}
}

func TestPRGateProgressEarlyExitIsIncomplete(t *testing.T) {
	fastPRGateProgress(t)

	t.Run("no report", func(t *testing.T) {
		run := newPRGateProgressRun(t, e2eCleanDCVerify)
		// dcredact fails on the report, so the gate cannot write one.
		failing, err := os.ReadFile(makeFailOnMarkerDCRedact(t, "gates_run"))
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(run.binDir, "dcredact"), failing, 0o755); err != nil { // #nosec G306 -- test executable
			t.Fatal(err)
		}
		gh := newFakePRGateGitHub(t, run.head)
		if code := run.action(gh, "animated", "gate-only"); code != prgate.ExitError {
			t.Fatalf("exit = %d, want %d", code, prgate.ExitError)
		}
		comments, _, _ := gh.snapshot()
		wantIncomplete(t, comments[1], run.head)
	})

	t.Run("review not posted", func(t *testing.T) {
		run := newPRGateProgressRun(t, e2eCleanDCVerify)
		run.manvi("", false, cleanManviReply(run.head), 0)
		gh := newFakePRGateGitHub(t, run.head)
		gh.before = func(w http.ResponseWriter, r *http.Request, _ string) bool {
			if strings.HasSuffix(r.URL.Path, "/reviews") {
				w.WriteHeader(http.StatusUnprocessableEntity)
				return true
			}
			return false
		}
		if code := run.action(gh, "animated", "manvi-review"); code != prgate.ExitError {
			t.Fatalf("exit = %d, want %d", code, prgate.ExitError)
		}
		comments, _, _ := gh.snapshot()
		// The result said Passed, but the status is now `error`.
		wantIncomplete(t, comments[1], run.head)
		if got := gh.statuses(); !slices.Equal(got, []string{"status:error:" + run.head}) {
			t.Fatalf("statuses = %v", got)
		}
		if want := []string{"https://github.com/o/r/actions/runs/4242"}; !slices.Equal(gh.statusTargets, want) {
			t.Fatalf("the status links to %v, want %v", gh.statusTargets, want)
		}
	})

	for _, sig := range []os.Signal{syscall.SIGTERM, os.Interrupt} {
		t.Run(sig.String(), func(t *testing.T) {
			run := newPRGateProgressRun(t, e2eCleanDCVerify)
			run.manvi("", true, cleanManviReply(run.head), 0)
			gh := newFakePRGateGitHub(t, run.head)
			var once sync.Once
			gh.onBody = func(body string) {
				if strings.Contains(body, "**Agent review**") {
					once.Do(func() {
						if self, err := os.FindProcess(os.Getpid()); err != nil || self.Signal(sig) != nil {
							t.Error("could not signal the test process")
						}
					})
				}
			}
			if code := run.action(gh, "animated", "manvi-review"); code != prgate.ExitError {
				t.Fatalf("exit = %d, want %d", code, prgate.ExitError)
			}
			comments, _, writes := gh.snapshot()
			wantIncomplete(t, comments[1], run.head)
			for _, want := range []string{"It stopped during: Agent review", "Static checks only, not the final result: Passed"} {
				if !strings.Contains(comments[1], want) {
					t.Fatalf("comment is missing %q:\n%s", want, comments[1])
				}
			}
			if len(comments) != 1 || len(gh.statuses()) != 0 {
				t.Fatalf("writes = %v, want one comment and no status", writes)
			}
		})
	}
}

// TestPRGateCommentAgreesWithTheStatus needs no progress: the comment used to say
// Passed next to a failing status.
func TestPRGateCommentAgreesWithTheStatus(t *testing.T) {
	for _, tc := range []struct {
		name     string
		dcverify string
		mode     string
		exit     int
		heading  string
		section  string
		status   string
	}{
		{"clean", e2eCleanDCVerify, "enforce", 0, "Passed", "No concerns found", "success"},
		{"changes required", e2eCleanDCVerify, "enforce", 10, "Blocked", "Changes required", "failure"},
		{"changes required, advisory", e2eCleanDCVerify, "advisory", 10, "Passed", "Changes required", "success"},
		{"needs review", e2eCleanDCVerify, "enforce", 11, "Blocked", "Needs review by a person", "failure"},
		{"crashed", e2eCleanDCVerify, "enforce", 1, "Error / Degraded", "The agent review did not finish", "error"},
		{"gate already failed", e2eSecretDCVerify, "enforce", 0, "Blocked", "No concerns found", "failure"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			run := newPRGateProgressRun(t, tc.dcverify)
			run.manvi("", false, cleanManviReply(run.head), tc.exit)
			gh := newFakePRGateGitHub(t, run.head)
			summary := filepath.Join(t.TempDir(), "summary.md")
			t.Setenv("GITHUB_STEP_SUMMARY", summary)
			run.action(gh, "off", "manvi-review", "--mode", tc.mode)
			comments, _, _ := gh.snapshot()
			if !strings.HasPrefix(comments[1], prgate.StickyMarker+"\n### DevCouncil PR Gate: "+tc.heading+"\n") || !strings.Contains(comments[1], tc.section) {
				t.Fatalf("want heading %q and %q in:\n%s", tc.heading, tc.section, comments[1])
			}
			if got := gh.statuses(); !slices.Equal(got, []string{"status:" + tc.status + ":" + run.head}) {
				t.Fatalf("statuses = %v, want %s", got, tc.status)
			}
			if want := []string{"https://github.com/o/r/actions/runs/4242"}; !slices.Equal(gh.statusTargets, want) {
				t.Fatalf("the status links to %v, want %v", gh.statusTargets, want)
			}
			if prgate.AppendResultMarker(mustReadFile(t, summary), run.head, "4242") != comments[1] {
				t.Fatal("the Job Summary differs from the comment")
			}
		})
	}
}

// TestPRGateReviewIsNotPostedTwice runs the same review again after its finding is
// already open on the pull request.
func TestPRGateReviewIsNotPostedTwice(t *testing.T) {
	run := newPRGateProgressRun(t, e2eCleanDCVerify)
	run.manvi("", false, `{"reviewed_head_sha":"`+run.head+`","summary":"One problem.","comments":[{"path":"app.go","line":2,"severity":"major","category":"logic","quote":"return 2","body":"Wrong value"}]}`, 10)
	gh := newFakePRGateGitHub(t, run.head)
	run.action(gh, "off", "manvi-review")
	if len(gh.reviews) != 1 || len(gh.reviews[0].Comments) != 1 {
		t.Fatalf("first run posted %+v", gh.reviews)
	}
	gh.reviewComments = []map[string]any{{
		"id": 5, "path": "app.go", "line": 2, "body": gh.reviews[0].Comments[0].Body,
		"user": map[string]string{"login": "github-actions[bot]", "type": "Bot"},
	}}
	if code := run.action(gh, "off", "manvi-review"); code != prgate.ExitFail {
		t.Fatalf("a finding that is already open changed the exit code to %d", code)
	}
	if len(gh.reviews) != 2 || len(gh.reviews[1].Comments) != 0 || !strings.Contains(gh.reviews[1].Body, "1 finding(s) already open") {
		t.Fatalf("second run posted %+v", gh.reviews[1:])
	}
}

// startTestProgress starts live progress for pull request 7 at head, with no gate
// behind it.
func startTestProgress(t *testing.T, ctx context.Context, gh *fakePRGateGitHub, head string) *prGateProgress {
	t.Helper()
	fastPRGateProgress(t)
	t.Setenv("GITHUB_TOKEN", "test-token")
	p := startPRGateProgress(ctx, prGateProgressOptions{
		Style: prgate.ProgressText, AgentReview: true, APIBase: gh.URL, GitHubRepository: "o/r",
		BaseRepoID: "100", HeadRepoID: "100", PRNumber: "7", HeadSHA: head,
	})
	if p == nil {
		t.Fatal("progress did not start")
	}
	return p
}

func TestPRGateProgressResultWaitsForTheWriteInFlight(t *testing.T) {
	head := strings.Repeat("a", 40)
	gh := newFakePRGateGitHub(t, head)
	inFlight := make(chan struct{})
	gh.before = func(_ http.ResponseWriter, r *http.Request, body string) bool {
		if r.Method == http.MethodPost && strings.Contains(body, progressMarkerPrefix) {
			close(inFlight)
			time.Sleep(30 * time.Millisecond) // GitHub is slow to apply it
		}
		return false
	}
	p := startTestProgress(t, t.Context(), gh, head)
	<-inFlight
	const result = prgate.StickyMarker + "\nthe result"
	if err := p.publishResult(t.Context(), &prgate.GitHubClient{APIBase: gh.URL, Token: "test-token"}, result); err != nil {
		t.Fatal(err)
	}
	p.settle()
	p.stage(prgate.StageAgent) // too late to matter
	p.finish()
	if comments, _, writes := gh.snapshot(); len(comments) != 1 || comments[1] != result || !slices.Equal(writes, []string{"comment", "edit:1"}) {
		t.Fatalf("comments = %v, writes = %v", comments, writes)
	}
}

// startTestRun is startTestProgress for one of several runs.
func startTestRun(t *testing.T, ctx context.Context, gh *fakePRGateGitHub, head, runID string) *prGateProgress {
	t.Helper()
	t.Setenv("GITHUB_SERVER_URL", "https://github.com")
	t.Setenv("GITHUB_RUN_ID", runID)
	return startTestProgress(t, ctx, gh, head)
}

// TestPRGateProgressLeavesTheCommentToALaterRun has two runs on the same commit,
// as when a pull request is opened and labeled at once.
func TestPRGateProgressLeavesTheCommentToALaterRun(t *testing.T) {
	head := strings.Repeat("a", 40)
	const report = prgate.StickyMarker + "\n### DevCouncil PR Gate: Passed\n"
	newGitHub := func(t *testing.T) (*fakePRGateGitHub, chan string) {
		gh := newFakePRGateGitHub(t, head)
		written := make(chan string, 64)
		gh.onBody = func(body string) { written <- body }
		return gh, written
	}
	// publish posts the result of the run whose ID is in the environment.
	publish := func(t *testing.T, p *prGateProgress, gh *fakePRGateGitHub) {
		t.Helper()
		client := &prgate.GitHubClient{APIBase: gh.URL, Token: "test-token"}
		if err := upsertPRGateResult(t.Context(), p, client, "o", "r", 7, head, report); err != nil {
			t.Fatal(err)
		}
		p.settle()
		p.finish()
	}
	resultOf := func(runID string) string { return prgate.AppendResultMarker(report, head, runID) }
	wantComment := func(t *testing.T, gh *fakePRGateGitHub, want string) {
		t.Helper()
		if comments, _, _ := gh.snapshot(); len(comments) != 1 || comments[1] != want {
			t.Fatalf("comments = %v, want only %q", comments, want)
		}
	}

	t.Run("cancelled after the later result", func(t *testing.T) {
		gh, written := newGitHub(t)
		ctx, cancel := context.WithCancel(t.Context())
		first := startTestRun(t, ctx, gh, head, "1")
		<-written
		second := startTestRun(t, t.Context(), gh, head, "2")
		<-written
		publish(t, second, gh)
		cancel()
		first.finish()
		wantComment(t, gh, resultOf("2"))
	})
	t.Run("started after the later result", func(t *testing.T) {
		gh, _ := newGitHub(t)
		gh.comments[1] = resultOf("2")
		first := startTestRun(t, t.Context(), gh, head, "1")
		first.finish()
		wantComment(t, gh, resultOf("2"))
	})
	t.Run("while the later one works", func(t *testing.T) {
		gh, written := newGitHub(t)
		second := startTestRun(t, t.Context(), gh, head, "2")
		theirs := <-written
		first := startTestRun(t, t.Context(), gh, head, "1")
		first.finish()
		wantComment(t, gh, theirs)
		// A result is still worth more than progress, whoever has it.
		t.Setenv("GITHUB_RUN_ID", "1")
		publish(t, startTestRun(t, t.Context(), gh, head, "1"), gh)
		wantComment(t, gh, resultOf("1"))
		second.finish()
		wantComment(t, gh, resultOf("1"))
	})
	t.Run("the later run takes over", func(t *testing.T) {
		gh, written := newGitHub(t)
		gh.comments[1] = resultOf("1")
		second := startTestRun(t, t.Context(), gh, head, "2")
		if marker, ok := prgate.ParseProgressMarker(<-written); !ok || marker.RunID != "2" {
			t.Fatalf("marker = %+v", marker)
		}
		second.finish()
		comments, _, _ := gh.snapshot()
		wantIncomplete(t, comments[1], head)
	})
}

// TestPRGateResultIsPostedAfterAStaleHead: just after a push, GitHub can still give
// the commit before it.
func TestPRGateResultIsPostedAfterAStaleHead(t *testing.T) {
	fastPRGateProgress(t)
	run := newPRGateProgressRun(t, e2eCleanDCVerify)
	gh := newFakePRGateGitHub(t, run.head)
	gh.comments[1] = prgate.StickyMarker + "\n### DevCouncil PR Gate: Passed (previous commit)\n"
	var stale sync.Once
	gh.before = func(w http.ResponseWriter, r *http.Request, _ string) (answered bool) {
		if r.URL.Path == "/repos/o/r/pulls/7" {
			stale.Do(func() {
				answered = true
				_, _ = fmt.Fprintf(w, `{"number":7,"state":"open","head":{"sha":%q,"repo":{"id":100}},"base":{"sha":%q,"repo":{"id":100}}}`,
					strings.Repeat("e", 40), run.base)
			})
		}
		return answered
	}
	if code := run.action(gh, "animated", "gate-only"); code != prgate.ExitPass {
		t.Fatalf("exit = %d", code)
	}
	if comments, _, _ := gh.snapshot(); strings.Contains(comments[1], "previous commit") || !strings.Contains(comments[1], "DevCouncil PR Gate: Passed") {
		t.Fatalf("the comment is not this commit's result:\n%s", comments[1])
	}
}

// TestPRGateProgressCancelledRunNeedNotUnwind cancels a run that never gets to its
// deferred finish, as when a child process holds it up until the runner kills it.
func TestPRGateProgressCancelledRunNeedNotUnwind(t *testing.T) {
	head := strings.Repeat("a", 40)
	gh := newFakePRGateGitHub(t, head)
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	written := make(chan string, 8)
	gh.onBody = func(body string) { written <- body }
	p := startTestProgress(t, ctx, gh, head)
	<-written
	cancel()
	select {
	case body := <-written:
		wantIncomplete(t, body, head)
	case <-time.After(5 * time.Second):
		t.Fatal("a cancelled run left its comment as it was")
	}
	p.finish() // waits for the one that is running
}
