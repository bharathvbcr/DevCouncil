package main

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	runID    = "9001"
	botLogin = prgate.DefaultStickyBotLogin
)

var (
	head  = strings.Repeat("a", 40)
	newer = strings.Repeat("b", 40)
)

type comment struct {
	ID   int64  `json:"id"`
	Body string `json:"body"`
	User struct {
		Login string `json:"login"`
		Type  string `json:"type"`
	} `json:"user"`
}

type status struct {
	State       string `json:"state"`
	Context     string `json:"context"`
	Description string `json:"description"`
	TargetURL   string `json:"target_url"`
}

// fakeGitHub is the part of GitHub these commands use, for pull request 7.
type fakeGitHub struct {
	t        *testing.T
	mu       sync.Mutex
	liveHead string
	closed   bool // the pull request was merged or closed
	comments []*comment
	statuses []status // newest first
	writes   []string // "METHOD path", in order
	// fail returns a non-zero HTTP status to answer a request with instead.
	fail func(method, path string) int
	// onGet runs before a GET is answered, to change the state mid-command.
	onGet func(path string)
	url   string
}

func newFakeGitHub(t *testing.T) *fakeGitHub {
	t.Helper()
	g := &fakeGitHub{t: t, liveHead: head}
	srv := httptest.NewServer(g)
	t.Cleanup(srv.Close)
	g.url = srv.URL
	return g
}

func (g *fakeGitHub) runURL() string { return g.url + "/o/r/actions/runs/" + runID }

func (g *fakeGitHub) addComment(login, body string) *comment {
	c := &comment{ID: int64(len(g.comments) + 100), Body: body}
	c.User.Login, c.User.Type = login, "Bot"
	if login != botLogin {
		c.User.Type = "User"
	}
	g.comments = append(g.comments, c)
	return c
}

func (g *fakeGitHub) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if r.Method != http.MethodGet {
		g.writes = append(g.writes, r.Method+" "+r.URL.Path)
	} else if g.onGet != nil {
		g.onGet(r.URL.Path)
	}
	if g.fail != nil {
		if code := g.fail(r.Method, r.URL.Path); code != 0 {
			w.WriteHeader(code)
			return
		}
	}
	reply := func(v any) { _ = json.NewEncoder(w).Encode(v) }
	pr := func() map[string]any {
		repo := map[string]any{"id": 11}
		state := "open"
		if g.closed {
			state = "closed"
		}
		return map[string]any{
			"number": 7, "state": state,
			"title": "SECRET-TITLE @everyone",
			"head":  map[string]any{"sha": g.liveHead, "ref": "SECRET-BRANCH", "repo": repo},
			"base":  map[string]any{"sha": strings.Repeat("c", 40), "repo": map[string]any{"id": 22}},
		}
	}
	var body struct{ Body string }
	switch p := strings.TrimPrefix(r.URL.Path, "/repos/o/r/"); {
	case r.Method == http.MethodGet && p == "pulls/7":
		reply(pr())
	case r.Method == http.MethodGet && (p == "commits/"+head+"/pulls" || p == "pulls"):
		reply([]any{pr()})
	case r.Method == http.MethodGet && p == "commits/"+head+"/statuses":
		reply(g.statuses)
	case r.Method == http.MethodPost && p == "statuses/"+head:
		var s status
		_ = json.NewDecoder(r.Body).Decode(&s)
		g.statuses = append([]status{s}, g.statuses...)
		reply(s)
	case r.Method == http.MethodGet && p == "issues/7/comments":
		reply(g.comments)
	case r.Method == http.MethodPost && p == "issues/7/comments":
		_ = json.NewDecoder(r.Body).Decode(&body)
		reply(g.addComment(botLogin, body.Body))
	case r.Method == http.MethodPatch && strings.HasPrefix(p, "issues/comments/"):
		_ = json.NewDecoder(r.Body).Decode(&body)
		for _, c := range g.comments {
			if strings.HasSuffix(p, fmt.Sprintf("/%d", c.ID)) {
				c.Body = body.Body
				reply(c)
				return
			}
		}
		w.WriteHeader(http.StatusNotFound)
	default:
		g.t.Errorf("unexpected request %s %s", r.Method, r.URL)
		w.WriteHeader(http.StatusTeapot)
	}
}

// exec runs one command with no real waiting. overrides are KEY=VALUE.
func (g *fakeGitHub) exec(cmd string, overrides ...string) (code int, log string, outputs string) {
	g.t.Helper()
	outPath := filepath.Join(g.t.TempDir(), "output")
	env := map[string]string{
		"GITHUB_REPOSITORY": "o/r", "GITHUB_REPO_ID": "22", "GITHUB_TOKEN": "tok",
		"GITHUB_API_URL": g.url, "GITHUB_SERVER_URL": g.url, "GITHUB_RUN_ID": runID,
		"WR_HEAD_SHA": head, "WR_HEAD_REPO_ID": "11", "WR_PULL_REQUESTS_JSON": "[]",
		"GITHUB_OUTPUT": outPath, "PR_NUMBER": "7", "DEVCOUNCIL_PR_GATE_PROGRESS": "animated",
	}
	for _, kv := range overrides {
		k, v, _ := strings.Cut(kv, "=")
		env[k] = v
	}
	getenv := func(k string) string { return env[k] }
	var stderr bytes.Buffer
	ctx := context.Background()
	j, err := newJob(getenv, &stderr)
	if err != nil {
		return run(ctx, []string{cmd}, getenv, &stderr), stderr.String(), ""
	}
	noWait := func(context.Context, time.Duration) error { return nil }
	j.sleep, j.client.Sleep = noWait, noWait
	step := j.settle
	if cmd == "begin" {
		step = j.begin
	}
	if err := step(ctx); err != nil {
		annotate(&stderr, "error", err.Error())
		code = exitError
	}
	raw, _ := os.ReadFile(outPath)
	return code, stderr.String(), string(raw)
}

func marker(t *testing.T, body string) prgate.ProgressMarker {
	t.Helper()
	m, ok := prgate.ParseProgressMarker(body)
	if !ok {
		t.Fatalf("no progress marker in:\n%s", body)
	}
	return m
}

func TestBeginPostsPendingAndWorkingComment(t *testing.T) {
	g := newFakeGitHub(t)
	code, log, outputs := g.exec("begin")
	if code != 0 {
		t.Fatalf("exit %d: %s", code, log)
	}
	if outputs != "pr_number=7\nstatus_pending=true\n" {
		t.Errorf("outputs = %q", outputs)
	}
	if len(g.statuses) != 1 || g.statuses[0].State != "pending" || g.statuses[0].TargetURL != g.runURL() {
		t.Errorf("statuses = %+v", g.statuses)
	}
	if len(g.comments) != 1 {
		t.Fatalf("%d comments", len(g.comments))
	}
	body := g.comments[0].Body
	if m := marker(t, body); m != (prgate.ProgressMarker{Kind: prgate.ProgressWorking, HeadSHA: head, RunID: runID}) {
		t.Errorf("marker = %+v", m)
	}
	if !strings.HasPrefix(body, prgate.StickyMarker+"\n") || !strings.Contains(body, "<picture>") || !strings.Contains(body, g.runURL()) {
		t.Errorf("body:\n%s", body)
	}
	if strings.Contains(body, "SECRET") {
		t.Errorf("pull request text reached the comment:\n%s", body)
	}
}

func TestBeginReplacesAnEarlierResultInPlace(t *testing.T) {
	g := newFakeGitHub(t)
	g.addComment("someone", prgate.StickyMarker+"\nplanted")
	old := g.addComment(botLogin, prgate.StickyMarker+"\n### DevCouncil PR Gate: Passed")
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	if len(g.comments) != 2 || marker(t, old.Body).RunID != runID || !strings.HasSuffix(g.comments[0].Body, "planted") {
		t.Errorf("comments = %q, %q", g.comments[0].Body, old.Body)
	}
}

func TestBeginLeavesALaterRunsComment(t *testing.T) {
	for _, tc := range []struct {
		run, sha string
		replaced bool
	}{
		{"9002", head, false}, // a later run on the same commit
		{"8999", head, true},
		{"9002", newer, true}, // another commit: the live head is ours
	} {
		g := newFakeGitHub(t)
		c := g.addComment(botLogin, workingBody(t, tc.sha, tc.run))
		before := c.Body
		if code, log, _ := g.exec("begin"); code != 0 {
			t.Fatal(log)
		}
		if (c.Body != before) != tc.replaced {
			t.Errorf("run %s on %.4s: replaced = %v", tc.run, tc.sha, c.Body != before)
		}
	}
}

func TestBeginStyles(t *testing.T) {
	g := newFakeGitHub(t)
	if code, log, _ := g.exec("begin", "DEVCOUNCIL_PR_GATE_PROGRESS="); code != 0 {
		t.Fatal(log)
	}
	if len(g.comments) != 0 || len(g.statuses) != 1 {
		t.Errorf("style off: %d comments, %d statuses", len(g.comments), len(g.statuses))
	}
	g = newFakeGitHub(t)
	if code, _, _ := g.exec("begin", "DEVCOUNCIL_PR_GATE_PROGRESS=text"); code != 0 || strings.Contains(g.comments[0].Body, "<picture>") {
		t.Error("style text posted a picture")
	}
	g = newFakeGitHub(t)
	if code, _, _ := g.exec("begin", "DEVCOUNCIL_PR_GATE_PROGRESS=loud"); code == 0 || len(g.writes) != 0 {
		t.Error("an unknown style was accepted")
	}
}

func TestBeginWritesNothingWhenTheHeadMoved(t *testing.T) {
	g := newFakeGitHub(t)
	g.liveHead = newer
	code, _, outputs := g.exec("begin")
	if code == 0 || len(g.writes) != 0 || outputs != "" {
		t.Errorf("exit %d, writes %v, outputs %q", code, g.writes, outputs)
	}
}

// A run can wait longer for a runner than the pull request stays open. There is
// then nothing to announce, which is not a fault.
func TestBeginOnAClosedPullRequestSucceedsAndWritesNothing(t *testing.T) {
	for name, prs := range map[string]string{
		"named by the event":  `[{"number":7,"head":{"sha":"` + head + `","repo":{"id":11}},"base":{"repo":{"id":22}}}]`,
		"found by its commit": "[]",
	} {
		t.Run(name, func(t *testing.T) {
			g := newFakeGitHub(t)
			g.closed = true
			code, log, outputs := g.exec("begin", "WR_PULL_REQUESTS_JSON="+prs)
			if code != 0 || strings.Contains(log, "::error") {
				t.Errorf("exit %d: %s", code, log)
			}
			if !strings.Contains(log, "::notice") || !strings.Contains(log, "closed") {
				t.Errorf("the log does not say why nothing was posted: %s", log)
			}
			if len(g.writes) != 0 || outputs != "" {
				t.Errorf("writes = %v, outputs = %q", g.writes, outputs)
			}
		})
	}
}

func TestBeginPartsAreIndependent(t *testing.T) {
	g := newFakeGitHub(t)
	g.fail = func(method, path string) int {
		if method == http.MethodPost && strings.Contains(path, "/statuses/") {
			return http.StatusForbidden
		}
		return 0
	}
	code, _, outputs := g.exec("begin")
	if code == 0 || len(g.comments) != 1 || outputs != "pr_number=7\n" {
		t.Errorf("status refused: exit %d, %d comments, outputs %q", code, len(g.comments), outputs)
	}

	g = newFakeGitHub(t)
	g.fail = func(_, path string) int {
		if strings.HasSuffix(path, "/comments") {
			return http.StatusBadGateway
		}
		return 0
	}
	code, _, outputs = g.exec("begin")
	if code == 0 || len(g.statuses) != 1 || !strings.Contains(outputs, "status_pending=true") {
		t.Errorf("comments down: exit %d, statuses %+v, outputs %q", code, g.statuses, outputs)
	}
}

func workingBody(t *testing.T, sha, run string) string {
	t.Helper()
	body, err := prgate.RenderProgress(prgate.ProgressState{
		HeadSHA: sha, Kind: prgate.ProgressWorking, Style: prgate.ProgressText, RunID: run,
		Plan: []prgate.ProgressStage{prgate.StageEvaluate}, Current: prgate.StageEvaluate,
	})
	if err != nil {
		t.Fatal(err)
	}
	return body
}

func TestSettleDeadRunEndsInErrorAndIncomplete(t *testing.T) {
	g := newFakeGitHub(t)
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	if code, log, _ := g.exec("settle"); code != 0 {
		t.Fatal(log)
	}
	if s := g.statuses[0]; s.State != "error" || s.Description != descIncomplete || s.TargetURL != g.runURL() {
		t.Errorf("status = %+v", s)
	}
	body := g.comments[0].Body
	if m := marker(t, body); m.Kind != prgate.ProgressIncomplete || !strings.Contains(body, "not a pass") {
		t.Errorf("body:\n%s", body)
	}

	// Settling again, as a re-run of the job would, changes nothing.
	writes := len(g.writes)
	if code, _, _ := g.exec("settle"); code != 0 || len(g.writes) != writes {
		t.Errorf("second settle wrote %v", g.writes[writes:])
	}
}

func TestSettleSupersededRun(t *testing.T) {
	g := newFakeGitHub(t)
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	before := g.comments[0].Body
	g.liveHead = newer
	code, log, _ := g.exec("settle")
	if code != 0 || strings.Contains(log, "::error") {
		t.Errorf("being superseded was reported as a fault: exit %d, %s", code, log)
	}
	// Not pending any more, not a pass, and it says why.
	if s := g.statuses[0]; s.State != "error" || s.Description != descSuperseded {
		t.Errorf("status = %+v", s)
	}
	if g.comments[0].Body != before {
		t.Error("the comment belongs to the newer commit's run and was edited")
	}
}

// The pull request closed after begin announced the run and before the analysis
// looked. The pending status must still end, and never as a pass.
func TestSettleAfterThePullRequestClosed(t *testing.T) {
	g := newFakeGitHub(t)
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	g.closed = true
	if code, log, _ := g.exec("settle"); code != 0 {
		t.Fatal(log)
	}
	if s := g.statuses[0]; s.State != "error" || s.Description != descClosed {
		t.Errorf("status = %+v", s)
	}
	if m := marker(t, g.comments[0].Body); m.Kind != prgate.ProgressIncomplete {
		t.Errorf("marker = %+v", m)
	}
}

func TestSettleNeverTouchesWhatIsNotItsOwn(t *testing.T) {
	const ctxName = prgate.StatusContext
	final := prgate.StickyMarker + "\n### DevCouncil PR Gate: Passed"
	for _, tc := range []struct {
		name    string
		status  func(g *fakeGitHub) []status
		comment string
	}{
		{"a final result", func(g *fakeGitHub) []status {
			return []status{{State: "success", Context: ctxName}, {State: "pending", Context: ctxName, TargetURL: g.runURL()}}
		}, final},
		{"a final failure from this run", func(g *fakeGitHub) []status {
			return []status{{State: "failure", Context: ctxName, TargetURL: g.runURL()}}
		}, final},
		{"another run's pending", func(g *fakeGitHub) []status {
			return []status{{State: "pending", Context: ctxName, TargetURL: g.runURL() + "2"}}
		}, "RUN:90012"},
		{"another context", func(g *fakeGitHub) []status {
			return []status{{State: "pending", Context: "ci", TargetURL: g.runURL()}}
		}, "HEAD"},
		{"a pending with no link", func(*fakeGitHub) []status {
			return []status{{State: "pending", Context: ctxName}}
		}, "QUOTED"},
		{"nothing at all", func(*fakeGitHub) []status { return nil }, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			g := newFakeGitHub(t)
			g.statuses = tc.status(g)
			// Someone else planting our exact text must not get it edited.
			g.addComment("someone", workingBody(t, head, runID))
			switch tc.comment {
			case "RUN:90012":
				g.addComment(botLogin, workingBody(t, head, "90012"))
			case "HEAD":
				g.addComment(botLogin, workingBody(t, newer, runID))
			case "QUOTED":
				g.addComment(botLogin, final+"\n\n"+workingBody(t, head, runID))
			case "":
			default:
				g.addComment(botLogin, tc.comment)
			}
			if code, log, _ := g.exec("settle"); code != 0 {
				t.Errorf("exit %d: %s", code, log)
			}
			if len(g.writes) != 0 {
				t.Errorf("writes = %v", g.writes)
			}
		})
	}
}

func TestSettleRetriesTheWholeCommentCheck(t *testing.T) {
	g := newFakeGitHub(t)
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	g.writes = nil
	failures := 1
	g.fail = func(method, _ string) int {
		if method == http.MethodPatch && failures > 0 {
			failures--
			return http.StatusBadGateway
		}
		return 0
	}
	if code, log, _ := g.exec("settle"); code != 0 || marker(t, g.comments[0].Body).Kind != prgate.ProgressIncomplete {
		t.Errorf("exit %d: %s", code, log)
	}

	// A newer run takes the comment over between the failed write and the next
	// attempt: the second attempt must notice and stand aside.
	g = newFakeGitHub(t)
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	taken := workingBody(t, head, "9002")
	g.fail = func(method, _ string) int {
		if method == http.MethodPatch {
			g.comments[0].Body = taken
			return http.StatusBadGateway
		}
		return 0
	}
	if code, log, _ := g.exec("settle"); code != 0 || g.comments[0].Body != taken {
		t.Errorf("exit %d: %s\n%s", code, log, g.comments[0].Body)
	}
	patches := 0
	for _, w := range g.writes {
		if strings.HasPrefix(w, http.MethodPatch) {
			patches++
		}
	}
	if patches != 1 {
		t.Errorf("the edit was sent %d times without checking the comment again", patches)
	}
}

func TestSettleHeadMovesWhileSettling(t *testing.T) {
	g := newFakeGitHub(t)
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	before := g.comments[0].Body
	g.onGet = func(path string) {
		if strings.HasSuffix(path, "/issues/7/comments") {
			g.liveHead = newer
		}
	}
	if code, log, _ := g.exec("settle"); code != 0 || g.comments[0].Body != before {
		t.Errorf("exit %d: %s", code, log)
	}
}

func TestSettlePartsAreIndependent(t *testing.T) {
	// The pull request cannot be read: the comment cannot be shown to be ours to
	// edit, but the status still must not stay pending.
	g := newFakeGitHub(t)
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	before := g.comments[0].Body
	g.fail = func(_, path string) int {
		if strings.HasSuffix(path, "/pulls/7") {
			return http.StatusInternalServerError
		}
		return 0
	}
	code, _, _ := g.exec("settle")
	if code == 0 || g.statuses[0].State != "error" || g.statuses[0].Description != descIncomplete || g.comments[0].Body != before {
		t.Errorf("exit %d, status %+v", code, g.statuses[0])
	}

	// The status cannot be read: leave it, and still fix the comment.
	g = newFakeGitHub(t)
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	g.fail = func(_, path string) int {
		if strings.HasSuffix(path, "/statuses") {
			return http.StatusForbidden
		}
		return 0
	}
	code, _, _ = g.exec("settle")
	if code == 0 || g.statuses[0].State != "pending" || marker(t, g.comments[0].Body).Kind != prgate.ProgressIncomplete {
		t.Errorf("exit %d, status %+v", code, g.statuses[0])
	}
}

func TestSettleCommentDeletedMeanwhile(t *testing.T) {
	g := newFakeGitHub(t)
	if code, log, _ := g.exec("begin"); code != 0 {
		t.Fatal(log)
	}
	g.fail = func(method, _ string) int {
		if method == http.MethodPatch {
			return http.StatusNotFound
		}
		return 0
	}
	if code, log, _ := g.exec("settle"); code != 0 {
		t.Errorf("exit %d: %s", code, log)
	}
}

func TestBadInputIsRefusedBeforeAnyRequest(t *testing.T) {
	for _, tc := range []struct{ cmd, override string }{
		{"begin", "GITHUB_REPOSITORY=not-a-repo"},
		{"begin", "GITHUB_TOKEN="},
		{"begin", "WR_HEAD_SHA=main"},
		{"begin", "WR_HEAD_REPO_ID=0"},
		{"begin", "GITHUB_REPO_ID=x"},
		{"begin", "GITHUB_RUN_ID=1\n::error::x"},
		{"settle", "GITHUB_RUN_ID="},
		{"settle", "GITHUB_SERVER_URL=http://example.com"},
		{"settle", "PR_NUMBER="},
		{"settle", "PR_NUMBER=-7"},
	} {
		g := newFakeGitHub(t)
		g.onGet = func(path string) { t.Errorf("%s with %q sent GET %s", tc.cmd, tc.override, path) }
		if code, _, _ := g.exec(tc.cmd, tc.override); code == 0 || len(g.writes) != 0 {
			t.Errorf("%s with %q: exit %d, writes %v", tc.cmd, tc.override, code, g.writes)
		}
	}
}

func TestRunDispatch(t *testing.T) {
	empty := func(string) string { return "" }
	for _, args := range [][]string{nil, {"post"}, {"begin", "extra"}} {
		var stderr bytes.Buffer
		if code := run(context.Background(), args, empty, &stderr); code != exitUsage || !strings.Contains(stderr.String(), "usage:") {
			t.Errorf("run(%q) = %d, %s", args, code, stderr.String())
		}
	}
	// Through the real entry point, with the real client settings.
	g := newFakeGitHub(t)
	env := map[string]string{
		"GITHUB_REPOSITORY": "o/r", "GITHUB_REPO_ID": "22", "GITHUB_TOKEN": "tok", "GITHUB_API_URL": g.url,
		"GITHUB_SERVER_URL": g.url, "GITHUB_RUN_ID": runID, "WR_HEAD_SHA": head, "WR_HEAD_REPO_ID": "11",
		"PR_NUMBER": "7", "DEVCOUNCIL_PR_GATE_PROGRESS": "animated",
	}
	for _, cmd := range []string{"begin", "settle"} {
		var stderr bytes.Buffer
		if code := run(context.Background(), []string{cmd}, func(k string) string { return env[k] }, &stderr); code != exitOK {
			t.Fatalf("%s: exit %d: %s", cmd, code, stderr.String())
		}
	}
	if g.statuses[0].State != "error" || marker(t, g.comments[0].Body).Kind != prgate.ProgressIncomplete {
		t.Errorf("after begin and settle: %+v\n%s", g.statuses[0], g.comments[0].Body)
	}
}

// The announce job builds this command with no Rust toolchain and no Gusset
// archive. Either dependency would break it, and only after a merge.
func TestBuildsWithoutCgoOrGusset(t *testing.T) {
	cmd := exec.Command("go", "list", "-deps", "-f", "{{.ImportPath}} {{len .CgoFiles}}", ".")
	cmd.Env = append(os.Environ(), "CGO_ENABLED=0")
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("go list: %v", err)
	}
	deps := strings.Fields(string(out))
	if !strings.Contains(string(out), "devcouncil/prgate 0\n") {
		t.Fatalf("go list did not report prgate:\n%s", out)
	}
	for i := 0; i+1 < len(deps); i += 2 {
		if deps[i] == "runtime/cgo" || strings.Contains(deps[i], "gusset") || deps[i+1] != "0" {
			t.Errorf("depends on %s (%s cgo files)", deps[i], deps[i+1])
		}
	}
	// With cgo on, a package with cgo files of its own would be compiled in; with
	// it off, go list would quietly drop those files. None of ours may have any.
	cmd = exec.Command("go", "list", "-deps", "-f", "{{if not .Standard}}{{.ImportPath}} {{len .CgoFiles}}{{end}}", ".")
	cmd.Env = append(os.Environ(), "CGO_ENABLED=1")
	if out, err = cmd.Output(); err != nil {
		t.Fatalf("go list: %v", err)
	}
	for _, line := range strings.Split(strings.TrimSpace(string(out)), "\n") {
		if line != "" && !strings.HasSuffix(line, " 0") {
			t.Errorf("a non-standard dependency uses cgo: %s", line)
		}
	}
}
