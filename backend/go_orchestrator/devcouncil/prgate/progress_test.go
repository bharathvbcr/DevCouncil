package prgate

import (
	"strings"
	"testing"
)

const testProgressHead = "0123456789abcdef0123456789abcdef01234567"

var testProgressPlan = []ProgressStage{StagePrepare, StageRigor, StageMap, StageEvaluate, StageAgent, StagePublish}

func workingState() ProgressState {
	return ProgressState{
		HeadSHA: testProgressHead,
		Kind:    ProgressWorking,
		Style:   ProgressAnimated,
		Plan:    testProgressPlan,
		Current: StageMap,
		RunURL:  "https://github.com/octo/repo/actions/runs/42",
		RunID:   "42",
	}
}

func mustRenderProgress(t *testing.T, s ProgressState) string {
	t.Helper()
	out, err := RenderProgress(s)
	if err != nil {
		t.Fatalf("RenderProgress(%+v): %v", s, err)
	}
	return out
}

func TestRenderProgressWorking(t *testing.T) {
	const want = StickyMarker + `
<!-- devcouncil:pr-gate-progress v1 state=working head=0123456789abcdef0123456789abcdef01234567 run=42 -->
### DevCouncil is reviewing ` + "`0123456789ab`" + `

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/bharathvbcr/DevCouncil/main/docs/assets/pr-review/v1/gate-working-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/bharathvbcr/DevCouncil/main/docs/assets/pr-review/v1/gate-working-light.svg">
  <img alt="Animation: a pulse travels from the changed code out to the code that calls it" src="https://raw.githubusercontent.com/bharathvbcr/DevCouncil/main/docs/assets/pr-review/v1/gate-working-light.svg" width="720">
</picture>

- ✅ Prepare the checkout (done)
- ✅ Verify the changed lines (done)
- ⏳ **Map callers and affected tests** (running)
- ⬜ Evaluate the gate (waiting)
- ⬜ Agent review (waiting)
- ⬜ Publish the result (waiting)

[View the run](https://github.com/octo/repo/actions/runs/42)

_This comment updates in place and is replaced by the result. If it still shows after an hour, the run was interrupted._
`
	if got := mustRenderProgress(t, workingState()); got != want {
		t.Errorf("got:\n%s\nwant:\n%s", got, want)
	}
}

func TestRenderProgressAgentStage(t *testing.T) {
	s := workingState()
	s.Current = StageAgent
	if got := mustRenderProgress(t, s); !strings.Contains(got, "- ⏳ **Agent review** (running)\n") || !strings.Contains(got, "agent-working-dark.svg") || strings.Contains(got, "gate-working") {
		t.Errorf("agent stage without details:\n%s", got)
	}
	s.Agent = AgentProgress{Phase: AgentPhaseReviewing, ReviewersDone: 1, ReviewersTotal: 2, FindingsSoFar: 3}
	if got := mustRenderProgress(t, s); !strings.Contains(got, "(running): reviewers are reading the change; reviewer 1 of 2 done, 3 finding(s) so far\n") {
		t.Errorf("agent details missing:\n%s", got)
	}
	// Counts belong to the agent stage and must not show on another one.
	s.Current = StagePublish
	if got := mustRenderProgress(t, s); strings.Contains(got, "reviewer 1") {
		t.Errorf("agent details on another stage:\n%s", got)
	}
}

func TestRenderProgressStyleAndKinds(t *testing.T) {
	s := workingState()
	s.Style = ProgressText
	if got := mustRenderProgress(t, s); strings.Contains(got, "<picture>") || !strings.Contains(got, "(running)") {
		t.Errorf("text style:\n%s", got)
	}
	for _, kind := range []ProgressKind{ProgressIncomplete, ProgressSuperseded} {
		s := workingState()
		s.Kind = kind
		for _, current := range []ProgressStage{"", StageMap} {
			s.Current = current
			got := mustRenderProgress(t, s)
			if !strings.Contains(got, "not a pass") {
				t.Errorf("%s does not say it is not a pass:\n%s", kind, got)
			}
			for _, bad := range []string{"<picture>", "✅", "⏳", "updates in place", "Passed"} {
				if strings.Contains(got, bad) {
					t.Errorf("%s contains %q:\n%s", kind, bad, got)
				}
			}
			if stopped := strings.Contains(got, "It stopped during: Map callers"); stopped != (kind == ProgressIncomplete && current != "") {
				t.Errorf("%s at %q, names the stage = %v:\n%s", kind, current, stopped, got)
			}
			if m, ok := ParseProgressMarker(got); !ok || m.Kind != kind {
				t.Errorf("%s marker = %+v, %v", kind, m, ok)
			}
		}
	}
	// A settle job knows no plan.
	mustRenderProgress(t, ProgressState{HeadSHA: testProgressHead, Kind: ProgressIncomplete, Style: ProgressText})
}

func TestRenderProgressRejectsInvalidFields(t *testing.T) {
	cases := map[string]func(*ProgressState){
		"no head":               func(s *ProgressState) { s.HeadSHA = "" },
		"short head":            func(s *ProgressState) { s.HeadSHA = "abc123" },
		"uppercase head":        func(s *ProgressState) { s.HeadSHA = strings.ToUpper(s.HeadSHA) },
		"head with marker":      func(s *ProgressState) { s.HeadSHA = s.HeadSHA[:36] + "--> " },
		"no kind":               func(s *ProgressState) { s.Kind = "" },
		"kind that is a result": func(s *ProgressState) { s.Kind = "success" },
		"no style":              func(s *ProgressState) { s.Style = "" },
		"style off":             func(s *ProgressState) { s.Style = ProgressOff },
		"unknown stage":         func(s *ProgressState) { s.Plan = []ProgressStage{StageMap, "@octocat"} },
		"repeated stage":        func(s *ProgressState) { s.Plan = []ProgressStage{StageMap, StageMap} },
		"empty plan":            func(s *ProgressState) { s.Plan = nil },
		"no current stage":      func(s *ProgressState) { s.Current = "" },
		"current not planned":   func(s *ProgressState) { s.Current = StageDuplicates },
		"unknown phase":         func(s *ProgressState) { s.Agent.Phase = "<b>" },
		"negative done":         func(s *ProgressState) { s.Agent.ReviewersDone = -1 },
		"more done than total":  func(s *ProgressState) { s.Agent = AgentProgress{ReviewersDone: 3, ReviewersTotal: 2} },
		"too many reviewers":    func(s *ProgressState) { s.Agent.ReviewersTotal = MaxProgressReviewers + 1 },
		"too many findings":     func(s *ProgressState) { s.Agent.FindingsSoFar = MaxProgressFindings + 1 },
		"negative findings":     func(s *ProgressState) { s.Agent.FindingsSoFar = -1 },
		"run ID with text":      func(s *ProgressState) { s.RunID = "1 -->" },
		"run ID leading zero":   func(s *ProgressState) { s.RunID = "01" },
		"cleartext run URL":     func(s *ProgressState) { s.RunURL = "http://github.com/o/r/actions/runs/1" },
		"run URL with markdown": func(s *ProgressState) { s.RunURL = "https://github.com/o/r/actions/runs/1)[x](y" },
		"run URL with userinfo": func(s *ProgressState) { s.RunURL = "https://a@github.com/o/r/actions/runs/1" },
		"other URL":             func(s *ProgressState) { s.RunURL = "https://github.com/o/r/pull/1" },
		"trailing newline":      func(s *ProgressState) { s.RunURL += "\n" },
	}
	for name, mutate := range cases {
		s := workingState()
		mutate(&s)
		if out, err := RenderProgress(s); err == nil || out != "" {
			t.Errorf("%s: RenderProgress accepted it:\n%s", name, out)
		}
		if out, err := RenderProgressBody(s); err == nil || out != "" {
			t.Errorf("%s: RenderProgressBody accepted it", name)
		}
		if out, err := ComposeInterim(s, StickyMarker+"\nreport"); err == nil || out != "" {
			t.Errorf("%s: ComposeInterim accepted it", name)
		}
	}
}

func TestRenderProgressBodyHasNoMarkers(t *testing.T) {
	got, err := RenderProgressBody(workingState())
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(got, "<!--") || !strings.HasPrefix(got, "### DevCouncil is reviewing") {
		t.Errorf("body:\n%s", got)
	}
	full := mustRenderProgress(t, workingState())
	withoutMarkers := strings.SplitN(full, "\n", 3)[2]
	if want := strings.Replace(withoutMarkers, "_This comment updates", "_This check updates", 1); got != want {
		t.Errorf("body differs from the comment:\n%s", got)
	}
}

func TestComposeInterim(t *testing.T) {
	report := StickyMarker + "\n### DevCouncil PR Gate: Passed\n\n- **Outcome:** `success`\n\nquoted " + StickyMarker + "\n"
	got, err := ComposeInterim(workingState(), report)
	if err != nil {
		t.Fatal(err)
	}
	banner := mustRenderProgress(t, workingState())
	if !strings.HasPrefix(got, banner) || strings.Count(got, StickyMarker) != 1 {
		t.Errorf("banner or marker wrong:\n%s", got)
	}
	if !strings.Contains(got, "not the final result: the review is still running") || !strings.Contains(got, "- **Outcome:** `success`") {
		t.Errorf("notice or report missing:\n%s", got)
	}
	// The report's own heading would read as a pass above a running review.
	if strings.Contains(got, "### DevCouncil PR Gate: Passed") || !strings.Contains(got, "### Static checks only, not the final result: Passed") {
		t.Errorf("report still has its final heading:\n%s", got)
	}
	if m, ok := ParseProgressMarker(got); !ok || m.Kind != ProgressWorking {
		t.Errorf("marker = %+v, %v", m, ok)
	}

	if got, err := ComposeInterim(workingState(), StickyMarker+"\n"); err != nil || got != banner {
		t.Errorf("empty report: %v\n%s", err, got)
	}
}

func TestComposeInterimCutsTheReportNotTheBanner(t *testing.T) {
	report := StickyMarker + "\n### DevCouncil PR Gate: Blocked\n" + strings.Repeat("- finding é\n", MaxCommentBytes/10)
	got, err := ComposeInterim(workingState(), report)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) > MaxCommentBytes || len(got) < MaxCommentBytes-100 {
		t.Errorf("length = %d, want just under %d", len(got), MaxCommentBytes)
	}
	if !strings.HasPrefix(got, mustRenderProgress(t, workingState())) || !strings.Contains(got[len(got)-100:], "Report truncated") {
		t.Errorf("banner cut or no truncation note: %q", got[len(got)-100:])
	}
}

func TestParseProgressMarker(t *testing.T) {
	line := "<!-- devcouncil:pr-gate-progress v1 state=incomplete head=" + testProgressHead + " run=0 -->"
	want := ProgressMarker{Kind: ProgressIncomplete, HeadSHA: testProgressHead, RunID: "0"}
	for _, body := range []string{
		StickyMarker + "\n" + line,
		StickyMarker + "\n" + line + "\nrest",
		StickyMarker + "\r\n" + line + "\r\nrest",
		"<!-- devcouncil:app-pr-gate -->\n" + line,
	} {
		if got, ok := ParseProgressMarker(body); !ok || got != want {
			t.Errorf("ParseProgressMarker(%q) = %+v, %v", body, got, ok)
		}
	}
	for name, body := range map[string]string{
		"empty":             "",
		"line 1":            line,
		"line 3":            StickyMarker + "\n\n" + line,
		"no sticky marker":  "hello\n" + line,
		"final report":      StickyMarker + "\n### DevCouncil PR Gate: Passed\n" + line,
		"text after":        StickyMarker + "\n" + line + " x",
		"text before":       StickyMarker + "\n " + line,
		"unknown state":     StickyMarker + "\n" + strings.Replace(line, "incomplete", "success", 1),
		"short head":        StickyMarker + "\n" + strings.Replace(line, testProgressHead, "abc", 1),
		"run with letters":  StickyMarker + "\n" + strings.Replace(line, "run=0", "run=0x1", 1),
		"future version":    StickyMarker + "\n" + strings.Replace(line, " v1 ", " v2 ", 1),
		"marker not closed": StickyMarker + "\n" + strings.TrimSuffix(line, "-->"),
	} {
		if got, ok := ParseProgressMarker(body); ok {
			t.Errorf("%s: accepted as %+v", name, got)
		}
	}
}

func TestParseProgressStyle(t *testing.T) {
	for raw, want := range map[string]ProgressStyle{
		"": ProgressOff, "  ": ProgressOff, "off": ProgressOff, "text": ProgressText, " animated\n": ProgressAnimated,
	} {
		if got, err := ParseProgressStyle(raw); err != nil || got != want {
			t.Errorf("ParseProgressStyle(%q) = %q, %v", raw, got, err)
		}
	}
	for _, raw := range []string{"on", "Animated", "true"} {
		if got, err := ParseProgressStyle(raw); err == nil || got != ProgressOff {
			t.Errorf("ParseProgressStyle(%q) = %q, %v, want off and an error", raw, got, err)
		}
	}
}

func TestBuildRunURL(t *testing.T) {
	for _, tc := range []struct{ server, repo, run, want string }{
		{"https://github.com", "octo/repo", "7", "https://github.com/octo/repo/actions/runs/7"},
		{"https://ghe.example:8443/", "o/r.x_y-z", "7", "https://ghe.example:8443/o/r.x_y-z/actions/runs/7"},
		{"http://127.0.0.1:9", "o/r", "7", "http://127.0.0.1:9/o/r/actions/runs/7"},
		{"http://github.com", "octo/repo", "7", ""},
		{"https://user@github.com", "octo/repo", "7", ""},
		{"https://github.com/path", "octo/repo", "7", ""},
		{"https://github.com?x=1", "octo/repo", "7", ""},
		{"", "octo/repo", "7", ""},
		{"https://github.com", "octo", "7", ""},
		{"https://github.com", "octo/../x", "7", ""},
		{"https://github.com", "octo/re)po", "7", ""},
		{"https://github.com", "octo/..", "7", ""},
		{"https://github.com", "octo/repo", "", ""},
		{"https://github.com", "octo/repo", "0", ""},
		{"https://github.com", "octo/repo", "7a", ""},
		{"https://github.com", "octo/repo", "7\n", ""},
	} {
		got := BuildRunURL(tc.server, tc.repo, tc.run)
		if got != tc.want {
			t.Errorf("BuildRunURL(%q, %q, %q) = %q, want %q", tc.server, tc.repo, tc.run, got, tc.want)
		}
		if got != "" {
			s := workingState()
			s.RunURL = got
			mustRenderProgress(t, s)
		}
	}
}

func TestResultMarker(t *testing.T) {
	head := strings.Repeat("a", 40)
	const report = StickyMarker + "\n### DevCouncil PR Gate: Passed\n"
	marked := AppendResultMarker(report, head, "42")
	if got, ok := ParseResultMarker(marked); !ok || got != (ResultMarker{HeadSHA: head, RunID: "42"}) || !strings.HasPrefix(marked, report) {
		t.Errorf("marker = %+v, %v in %q", got, ok, marked)
	}
	if got, ok := ParseResultMarker(AppendResultMarker(report, head, "")); !ok || got.RunID != "0" {
		t.Errorf("unknown run: %+v, %v", got, ok)
	}
	if _, ok := ParseProgressMarker(marked); ok {
		t.Error("a result reads as progress")
	}
	for _, bad := range [][2]string{{"abc", "1"}, {head, "1 -->"}, {head, "01"}} {
		if got := AppendResultMarker(report, bad[0], bad[1]); got != report {
			t.Errorf("%v: %q", bad, got)
		}
	}
	for _, body := range []string{"", report, marked + "more text"} {
		if got, ok := ParseResultMarker(body); ok {
			t.Errorf("%q: %+v", body, got)
		}
	}
	if len(AppendResultMarker(strings.Repeat("x", MaxCommentBytes), head, strings.Repeat("9", 20))) > 65_535 {
		t.Error("a marked report can be too long for GitHub")
	}
}
