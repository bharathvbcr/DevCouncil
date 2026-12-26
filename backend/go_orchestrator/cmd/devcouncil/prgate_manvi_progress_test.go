package main

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestParseManviProgressLineIsStrict(t *testing.T) {
	line := func(schema, phase, done, total, findings string) string {
		return `{"schema":"` + schema + `","phase":"` + phase + `","reviewers_done":` + done + `,"reviewers_total":` + total + `,"findings":` + findings + `}`
	}
	const schema = "manvi.review_progress/v1"
	got, ok := parseManviProgressLine([]byte(line(schema, "reviewing", "1", "2", "3")))
	want := prgate.AgentProgress{Phase: prgate.AgentPhaseReviewing, ReviewersDone: 1, ReviewersTotal: 2, FindingsSoFar: 3}
	if !ok || got != want {
		t.Fatalf("valid line = %+v, %v", got, ok)
	}
	for name, bad := range map[string]string{
		"empty":              "",
		"not JSON":           "reviewing 1/2",
		"trailing data":      line(schema, "reviewing", "1", "2", "3") + "{}",
		"unknown schema":     line("manvi.review_progress/v2", "reviewing", "1", "2", "3"),
		"unknown phase":      line(schema, "**approved**", "1", "2", "3"),
		"no phase":           line(schema, "", "1", "2", "3"),
		"too many reviewers": line(schema, "reviewing", "1", "65", "3"),
		"more done than all": line(schema, "reviewing", "3", "2", "3"),
		"negative":           line(schema, "reviewing", "-1", "2", "3"),
		"too many findings":  line(schema, "reviewing", "1", "2", "1001"),
		"fraction":           line(schema, "reviewing", "1.5", "2", "3"),
		"text for a count":   line(schema, "reviewing", `"1"`, "2", "3"),
	} {
		if got, ok := parseManviProgressLine([]byte(bad)); ok {
			t.Errorf("%s: accepted as %+v", name, got)
		}
	}
}

func TestManviProgressReaderFollowsAGrowingFile(t *testing.T) {
	event := func(done int) string {
		raw, _ := json.Marshal(map[string]any{"schema": manviProgressSchema, "phase": "reviewing", "reviewers_done": done, "reviewers_total": 9, "findings": 0})
		return string(raw) + "\n"
	}
	var done []int
	m := manviProgressReader{report: func(p prgate.AgentProgress) { done = append(done, p.ReviewersDone) }}
	first := event(1)
	for _, chunk := range []string{
		first[:20], first[20:], // a line that arrives in two parts
		event(2) + "garbage\n" + event(3),
		strings.Repeat("x", maxManviProgressLineBytes), "x" + event(4), // one long line
		strings.TrimSuffix(event(5), "}\n") + strings.Repeat(" ", maxManviProgressLineBytes) + "}\n", // valid but too long
		event(6),
	} {
		if !m.readFrom(strings.NewReader(chunk)) {
			t.Fatalf("stopped early at %q", chunk)
		}
	}
	if want := []int{1, 2, 3, 6}; !slices.Equal(done, want) {
		t.Fatalf("reported %v, want %v", done, want)
	}

	// The total is capped however much more there is.
	flood := strings.NewReader(strings.Repeat("\n", 2*maxManviProgressBytes) + event(7))
	if m.readFrom(flood) || m.total != maxManviProgressBytes {
		t.Fatalf("read %d bytes in all, want exactly %d and a stop", m.total, maxManviProgressBytes)
	}
	if m.readFrom(strings.NewReader(event(8))) || slices.Contains(done, 8) {
		t.Fatal("read on after the cap")
	}
}

func TestFollowManviProgress(t *testing.T) {
	repo := t.TempDir()
	t.Setenv("RUNNER_TEMP", t.TempDir())
	reports := make(chan prgate.AgentProgress, 4)
	following, err := followManviProgress(repo, time.Millisecond, func(p prgate.AgentProgress) { reports <- p })
	if err != nil {
		t.Fatal(err)
	}
	info, err := os.Lstat(following.path)
	if err != nil || !info.Mode().IsRegular() || !filepath.IsAbs(following.path) {
		t.Fatalf("progress file %q: %v, %v", following.path, info, err)
	}
	// Manvi opens it to append.
	f, err := os.OpenFile(following.path, os.O_WRONLY|os.O_APPEND, 0)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(`{"schema":"manvi.review_progress/v1","phase":"gate","reviewers_done":0,"reviewers_total":0,"findings":0}` + "\n")
	_ = f.Close()
	select {
	case p := <-reports:
		if p.Phase != prgate.AgentPhaseGate {
			t.Fatalf("reported %+v", p)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("nothing reported")
	}
	following.close()
	if _, err := os.Stat(filepath.Dir(following.path)); !os.IsNotExist(err) {
		t.Fatalf("the progress directory was left behind: %v", err)
	}

	// Never inside the repository, where the code under review could write it.
	t.Setenv("RUNNER_TEMP", repo)
	if _, err := followManviProgress(repo, time.Millisecond, nil); err == nil {
		t.Fatal("followed a file inside the repository")
	}
	if left, _ := os.ReadDir(repo); len(left) != 0 {
		t.Fatalf("left %v in the repository", left)
	}
}

func TestPRGateReviewTimeout(t *testing.T) {
	for raw, want := range map[string]time.Duration{"": 15 * time.Minute, " 20m ": 20 * time.Minute, "90s": 90 * time.Second} {
		t.Setenv(prGateReviewTimeoutEnv, raw)
		if got, err := prGateReviewTimeout(); err != nil || got != want {
			t.Errorf("%q = %v, %v; want %v", raw, got, err, want)
		}
	}
	for _, raw := range []string{"15", "soon", "0", "-5m"} {
		t.Setenv(prGateReviewTimeoutEnv, raw)
		if got, err := prGateReviewTimeout(); err == nil {
			t.Errorf("%q accepted as %v", raw, got)
		}
		if code := runPRGateAction([]string{"--review-mode", "manvi-review", "--repo", t.TempDir()}); code != prgate.ExitUsage {
			t.Errorf("%q: exit = %d, want %d", raw, code, prgate.ExitUsage)
		}
	}
	if got := manviReviewTimeout(15 * time.Minute); got != 14*time.Minute+30*time.Second {
		t.Errorf("Manvi gets %v of 15m", got)
	}
	if got := manviReviewTimeout(40 * time.Second); got != 20*time.Second {
		t.Errorf("Manvi gets %v of 40s, want a timeout that is still positive", got)
	}
}

func TestPullRequestTextFromEvent(t *testing.T) {
	path := filepath.Join(t.TempDir(), "event.json")
	write := func(number int, title, body any) {
		t.Helper()
		raw, err := json.Marshal(map[string]any{"pull_request": map[string]any{"number": number, "title": title, "body": body}})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, raw, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	write(7, " Fix\x00 it\nnow ", "Line 1\n\x1b[31mLine\x00 2")
	if title, body := pullRequestTextFromEvent(path, 7); title != "Fix it now" || body != "Line 1\n[31mLine 2" {
		t.Fatalf("title %q, description %q", title, body)
	}
	if title, body := pullRequestTextFromEvent(path, 8); title != "" || body != "" {
		t.Fatalf("took another pull request's text: %q, %q", title, body)
	}
	write(7, strings.Repeat("é", maxManviTitleBytes), strings.Repeat("é", maxManviDescriptionBytes))
	title, body := pullRequestTextFromEvent(path, 7)
	if len(title) != maxManviTitleBytes || len(body) != maxManviDescriptionBytes || !utf8.ValidString(title) || !utf8.ValidString(body) {
		t.Fatalf("title %d bytes, description %d bytes", len(title), len(body))
	}
	write(7, "No description", nil)
	if title, body := pullRequestTextFromEvent(path, 7); title != "No description" || body != "" {
		t.Fatalf("title %q, description %q", title, body)
	}
	for _, missing := range []string{"", filepath.Join(t.TempDir(), "none.json")} {
		if title, body := pullRequestTextFromEvent(missing, 7); title != "" || body != "" {
			t.Fatalf("%q gave %q, %q", missing, title, body)
		}
	}
}

// resolvedPath is path without symbolic links, as the action passes it on. The
// temporary directory is behind one on macOS.
func resolvedPath(t *testing.T, path string) string {
	t.Helper()
	resolved, err := filepath.EvalSymlinks(path)
	if err != nil {
		t.Fatal(err)
	}
	return resolved
}

// TestPRGateActionTellsManviAboutThePullRequest checks the arguments Manvi really
// gets, one per line, with text that a shell would act on.
func TestPRGateActionTellsManviAboutThePullRequest(t *testing.T) {
	run := newPRGateProgressRun(t, e2eCleanDCVerify)
	args := filepath.Join(t.TempDir(), "args")
	run.manvi(`printf '%s\n' "$@" > '`+args+`'; printf 'progress=%s\n' "${MANVI_REVIEW_PROGRESS_FILE-unset}" >> '`+args+`'`, false, cleanManviReply(run.head), 0)
	event := filepath.Join(t.TempDir(), "event.json")
	const title = "$(touch pwned) `id`; --timeout 1h"
	raw, _ := json.Marshal(map[string]any{"pull_request": map[string]any{"number": 7, "title": title, "body": "--json=false"}})
	if err := os.WriteFile(event, raw, 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("GITHUB_EVENT_PATH", event)
	t.Setenv(prGateReviewTimeoutEnv, "20m")
	// One inherited from the job is not ours to pass on.
	t.Setenv(manviProgressFileEnv, "/somewhere/else")
	gh := newFakePRGateGitHub(t, run.head)
	if code := run.action(gh, "off", "manvi-review"); code != prgate.ExitPass {
		t.Fatalf("exit = %d", code)
	}
	want := strings.Join([]string{
		"review", "--checkout", resolvedPath(t, run.repo), "--base", run.base, "--head", run.head, "--json", "--refresh-devmap-index",
		"--timeout", "19m30s", "--repo", "o/r", "--pr", "7", "--title", title, "--description", "--json=false", "progress=unset", "",
	}, "\n")
	if got := mustReadFile(t, args); got != want {
		t.Fatalf("manvi got:\n%s\nwant:\n%s", got, want)
	}
}

func TestParseManviOptions(t *testing.T) {
	names := []string{"--timeout", "--repo", "--pr", "--title", "--description", manviProgressFileEnv}
	for _, tc := range []struct {
		name, help string
		want       bool
	}{{"new", newManviHelp, true}, {"old", oldManviHelp, false}, {"none", "", false}} {
		options := parseManviOptions(tc.help)
		for _, name := range names {
			if options[name] != tc.want {
				t.Errorf("%s help: %s = %v, want %v", tc.name, name, options[name], tc.want)
			}
		}
	}
}

// TestProbeManviOptions checks where and with what the probe runs, and that every
// way it can go wrong gives no options, soon.
func TestProbeManviOptions(t *testing.T) {
	testsupport.RequireShellFakes(t)
	temp, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	t.Setenv("RUNNER_TEMP", temp)
	repo := t.TempDir()
	bin, seen := filepath.Join(t.TempDir(), "manvi"), filepath.Join(t.TempDir(), "seen")
	probe := func(ctx context.Context, script string, timeout time.Duration) (manviOptions, error) {
		t.Helper()
		if err := os.WriteFile(bin, []byte("#!/bin/sh\n"+script+"\n"), 0o755); err != nil { // #nosec G306 -- test executable
			t.Fatal(err)
		}
		options, err := probeManviOptions(ctx, bin, repo, []string{"PATH=" + os.Getenv("PATH"), "ONLY=this"}, timeout)
		if left, _ := os.ReadDir(temp); len(left) != 0 {
			t.Errorf("the probe left %v behind", left)
		}
		return options, err
	}

	t.Setenv("GITHUB_TOKEN", "not for manvi")
	options, err := probe(t.Context(), `{ pwd; ls -A; echo "$*|$ONLY|${GITHUB_TOKEN-unset}|${MANVI_REVIEW_PROGRESS_FILE-unset}"; } > '`+seen+`'; echo '  --timeout D  x'`, time.Minute)
	if err != nil || !options["--timeout"] || options["--repo"] {
		t.Fatalf("options = %v, %v", options, err)
	}
	dir, rest, _ := strings.Cut(mustReadFile(t, seen), "\n")
	if filepath.Dir(dir) != temp || rest != "review --help|this|unset|unset\n" {
		t.Fatalf("the probe ran in %q and saw %q", dir, rest)
	}

	cancelled, cancel := context.WithCancel(t.Context())
	cancel()
	const help = "echo '  --timeout D  x'\n"
	for name, tc := range map[string]struct {
		ctx     context.Context
		script  string
		timeout time.Duration
	}{
		"exit 1":    {t.Context(), help + "exit 1", time.Minute},
		"too much":  {t.Context(), help + "dd if=/dev/zero bs=1024 count=65 2>/dev/null | tr '\\0' 'a'", time.Minute},
		"hangs":     {t.Context(), help + "exec sleep 60", 200 * time.Millisecond},
		"cancelled": {cancelled, help, time.Minute},
	} {
		start := time.Now()
		if options, err := probe(tc.ctx, tc.script, tc.timeout); err == nil || options != nil {
			t.Errorf("%s: options = %v, %v; want none and an error", name, options, err)
		}
		if took := time.Since(start); took > 10*time.Second {
			t.Errorf("%s took %s", name, took)
		}
	}
	if _, err := probeManviOptions(t.Context(), filepath.Join(repo, "none"), repo, nil, time.Minute); err == nil {
		t.Error("a missing binary gave options")
	}
	t.Setenv("RUNNER_TEMP", repo)
	if options, err := probeManviOptions(t.Context(), bin, repo, nil, time.Minute); err == nil || options != nil {
		t.Errorf("probed inside the repository: %v, %v", options, err)
	}
}

// TestPRGateActionWorksWithAnOlderManvi runs the whole action, with progress on,
// against a Manvi that refuses everything new, and against ones that do not answer
// the probe. Each must get exactly the arguments of the first release.
func TestPRGateActionWorksWithAnOlderManvi(t *testing.T) {
	fastPRGateProgress(t)
	event := filepath.Join(t.TempDir(), "event.json")
	if err := os.WriteFile(event, []byte(`{"pull_request":{"number":7,"title":"T","body":"B"}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	broken := func(onHelp string) string {
		return strings.Replace(oldManviCLI, "then manvi_help; exit 0; fi", "then "+onHelp+"; fi", 1)
	}
	for name, cli := range map[string]string{
		"old":                  oldManviCLI,
		"help fails":           broken("manvi_help; echo '  --timeout D'; exit 1"),
		"help is not for that": broken("echo '{}'; exit 0"),
	} {
		t.Run(name, func(t *testing.T) {
			run := newPRGateProgressRun(t, e2eCleanDCVerify)
			t.Setenv("GITHUB_EVENT_PATH", event)
			args := filepath.Join(t.TempDir(), "args")
			run.manviCLI(cli, `printf '%s\n' "$@" "progress=${MANVI_REVIEW_PROGRESS_FILE-unset}" > '`+args+`'`, false, cleanManviReply(run.head), 0)
			gh := newFakePRGateGitHub(t, run.head)
			if code := run.action(gh, "animated", "manvi-review"); code != prgate.ExitPass {
				t.Fatalf("exit = %d, want %d", code, prgate.ExitPass)
			}
			want := strings.Join([]string{
				"review", "--checkout", resolvedPath(t, run.repo), "--base", run.base, "--head", run.head, "--json", "--refresh-devmap-index", "progress=unset", "",
			}, "\n")
			if got := mustReadFile(t, args); got != want {
				t.Fatalf("manvi got:\n%s\nwant:\n%s", got, want)
			}
			comments, bodies, _ := gh.snapshot()
			if !strings.Contains(comments[1], "No concerns found") || strings.Contains(strings.Join(bodies, ""), "reviewer ") {
				t.Fatalf("comments = %v", bodies)
			}
			if got := gh.statuses(); !slices.Equal(got, []string{"status:success:" + run.head}) {
				t.Fatalf("statuses = %v", got)
			}
		})
	}
}

func TestManviReviewSummary(t *testing.T) {
	for name, tc := range map[string]struct {
		raw  string
		exit int
		want prgate.AgentReviewSummary
	}{
		"record": {
			`{"verdict":{"recommendation":"no_concerns_found"},"review_record":{"findings":[
				{"severity":"blocker","resolution":"open"},{"severity":"major"},{"severity":"nit","resolution":"open"},
				{"severity":"blocker","resolution":"fixed"},{"severity":"blocker","resolution":"contested"}]},
			"comments":[{"severity":"nit"}],"files_reviewed":["a","b"],"files_omitted":[{}],"files_skipped":["c"],"unanchored_findings":["F1"],"degraded":[{}]}`,
			10, // decides, whatever the verdict says
			prgate.AgentReviewSummary{Recommendation: "changes_required", Blockers: 1, Majors: 1, Nits: 1, FilesReviewed: 2, FilesOmitted: 2, Unanchored: 1, Degraded: true},
		},
		"comments only": {
			`{"comments":[{"severity":"warning"},{"severity":"critical"},{"severity":""}]}`, 11,
			prgate.AgentReviewSummary{Recommendation: "needs_review", Blockers: 1, Minors: 2},
		},
		"other shapes": {
			`{"review_record":"none","comments":{},"files_reviewed":3,"degraded":false}`, 0,
			prgate.AgentReviewSummary{Recommendation: "no_concerns_found"},
		},
		"no reviewer finished": {
			`{"review_kind":"deterministic","files_reviewed":["a","b"],"files_omitted":[{}],"review_record":{"findings":[],
				"reviewers":[{"id":"s-1","persona":"s","status":"failed"},{"id":"c-1","persona":"c","status":"cancelled"}]}}`, 11,
			prgate.AgentReviewSummary{Recommendation: "needs_review", ReviewersTotal: 2, FilesOmitted: 3, Degraded: true},
		},
		"one of two finished": {
			`{"review_kind":"agent","files_reviewed":["a"],"review_record":{"reviewers":[{"persona":"s","status":"failed"},{"persona":"c","status":"completed"}]}}`, 11,
			prgate.AgentReviewSummary{Recommendation: "needs_review", ReviewersFinished: 1, ReviewersTotal: 2, FilesReviewed: 1, Degraded: true},
		},
		"all finished": {
			`{"files_reviewed":["a"],"review_record":{"reviewers":[{"persona":"s","status":"completed"},{"persona":"c","status":"completed"}]}}`, 0,
			prgate.AgentReviewSummary{Recommendation: "no_concerns_found", ReviewersFinished: 2, ReviewersTotal: 2, FilesReviewed: 1},
		},
		"unreadable reviewers did not finish": {
			`{"review_record":{"findings":[{"severity":"major"}],"reviewers":["completed",{"status":1},{"persona":7,"status":"completed"},{"persona":"c","status":"completed"},null]}}`, 0,
			prgate.AgentReviewSummary{Recommendation: "no_concerns_found", Majors: 1, ReviewersFinished: 1, ReviewersTotal: 5, Degraded: true},
		},
		"reviewers of another shape": {
			`{"files_reviewed":["a"],"review_record":{"findings":[{"severity":"major"}],"reviewers":2}}`, 0,
			prgate.AgentReviewSummary{Recommendation: "no_concerns_found", Majors: 1, FilesReviewed: 1},
		},
		"findings over the cap": {
			`{"findings_over_cap":32,"reviewers_at_cap":2,"files_reviewed":["a"],"review_record":{"reviewers":[{"persona":"s","status":"completed"}]}}`, 10,
			prgate.AgentReviewSummary{Recommendation: "changes_required", ReviewersFinished: 1, ReviewersTotal: 1, FilesReviewed: 1, FindingsOverCap: 32, ReviewersAtCap: 2, Degraded: true},
		},
		"negative counts": {
			`{"findings_over_cap":-1,"reviewers_at_cap":-2}`, 0, prgate.AgentReviewSummary{Recommendation: "no_concerns_found"},
		},
		// The triage model is not a reviewer, whether or not this Manvi says so.
		"triage only": {
			`{"review_kind":"lappi_triage","files_reviewed":["a"],"review_record":{"reviewers":[{"persona":"lappi-pr-triage","status":"completed"}]}}`, 0,
			prgate.AgentReviewSummary{Recommendation: "no_concerns_found", NoReviewers: true, FilesOmitted: 1},
		},
		"triage only, no review_kind": {
			`{"files_reviewed":["a"],"review_record":{"reviewers":[{"persona":"lappi-pr-triage","status":"completed"}]}}`, 0,
			prgate.AgentReviewSummary{Recommendation: "no_concerns_found", NoReviewers: true, FilesOmitted: 1},
		},
		"triage gave no answer": {
			`{"review_kind":"deterministic","files_reviewed":["a"],"review_record":{"reviewers":[{"persona":"lappi-pr-triage","status":"failed"}]}}`, 11,
			prgate.AgentReviewSummary{Recommendation: "needs_review", NoReviewers: true, FilesOmitted: 1, Degraded: true},
		},
		"not an object": {`[]`, 0, prgate.AgentReviewSummary{Recommendation: "no_concerns_found"}},
	} {
		if got := manviReviewSummary([]byte(tc.raw), tc.exit); got != tc.want {
			t.Errorf("%s: got %+v, want %+v", name, got, tc.want)
		}
	}
}
