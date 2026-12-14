package main

import (
	"encoding/json/v2"
	"fmt"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

var key = &CallersKey{MinRecall: 0.85, Key: []Caller{
	{Name: "runDevmap", Path: "backend/go_orchestrator/cmd/devcouncil/main.go"},
	{Name: "Run", Path: "backend/go_orchestrator/devcouncil/components/install.go"},
	{Name: "invokeIn", Path: "backend/go_orchestrator/dc/devmap/devmap.go"},
}}

func TestGradeCallersAcceptsReceiverAndQualifiedForms(t *testing.T) {
	ans := "Here they are:\n" +
		"- `CALLER` `runDevmap` `backend/go_orchestrator/cmd/devcouncil/main.go`\n" +
		"CALLER (ExecRunner).Run backend/go_orchestrator/devcouncil/components/install.go:124\n" +
		"CALLER Client.invokeIn ./backend/go_orchestrator/dc/devmap/devmap.go\n"
	g := GradeCallers(ans, key)
	if !g.Pass || g.Score != 1 {
		t.Fatalf("want full recall, got %+v", g)
	}
}

func TestGradeCallersMatchesNameAndPathTogether(t *testing.T) {
	// The right name in the wrong file is not the caller the key names.
	ans := "CALLER Run backend/go_orchestrator/devcouncil/components/build.go\nCALLER runDevmap backend/go_orchestrator/cmd/devcouncil/main.go\n"
	g := GradeCallers(ans, key)
	if g.Pass || math.Abs(g.Score-1.0/3) > 1e-9 {
		t.Fatalf("want 1/3 and a fail, got %+v", g)
	}
	if !strings.Contains(g.Detail, "1 line(s) not in key") {
		t.Fatalf("extra line not reported: %s", g.Detail)
	}
}

func TestGradeCallersAcceptsAModuleRelativeSuffix(t *testing.T) {
	ans := "CALLER runDevmap cmd/devcouncil/main.go\nCALLER Run devcouncil/components/install.go\nCALLER invokeIn dc/devmap/devmap.go\n"
	if g := GradeCallers(ans, key); !g.Pass {
		t.Fatalf("module-relative paths refused: %+v", g)
	}
	// A bare file name is too loose to stand for a path.
	if g := GradeCallers("CALLER runDevmap main.go\n", key); g.Score != 0 {
		t.Fatalf("bare file name accepted: %+v", g)
	}
}

func TestGradeCallersEmptyAnswerFails(t *testing.T) {
	if g := GradeCallers("I could not find any.", key); g.Pass || g.Score != 0 {
		t.Fatalf("empty answer passed: %+v", g)
	}
}

func TestGradeFacts(t *testing.T) {
	facts := []Fact{{All: []string{`\b500\b`}}, {All: []string{`\b170\b`}}}
	if g := GradeFacts("falls back to 500; about 170 steps", facts); !g.Pass {
		t.Fatalf("%+v", g)
	}
	if g := GradeFacts("falls back to 5000", facts); g.Pass || g.Score != 0 {
		t.Fatalf("%+v", g)
	}
}

const stream = `{"type":"system","subtype":"init","model":"claude-sonnet-5-5","mcp_servers":[{"name":"devmap","status":"connected"}]}
not json
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__devmap__devmap_search","input":{"query":"x"}},{"type":"tool_use","name":"Bash","input":{"command":"devmap impact foo"}}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"hi"},{"type":"tool_use","name":"Read","input":{"file_path":"a"}}]}}
{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.42,"num_turns":3,"result":"done","usage":{"input_tokens":1},"modelUsage":{"claude-sonnet-5-5":{"inputTokens":100,"outputTokens":20,"cacheReadInputTokens":1000,"cacheCreationInputTokens":300,"costUSD":0.4},"claude-haiku-5-5":{"inputTokens":10,"outputTokens":2,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"costUSD":0.02}}}
`

func TestParseStreamSumsEveryModel(t *testing.T) {
	m := ParseStream(strings.NewReader(stream))
	if !m.SawResult || m.CostUSD != 0.42 || m.Turns != 3 || m.FinalText != "done" {
		t.Fatalf("result fields: %+v", m)
	}
	if m.InputTokens != 110 || m.OutputTokens != 22 || m.CacheReadTokens != 1000 || m.CacheWriteTokens != 300 || m.TotalTokens != 1432 {
		t.Fatalf("token sums: %+v", m)
	}
	if m.ToolCalls != 3 || m.MCPCalls != 1 || m.DevmapShell != 1 || m.BadLines != 1 {
		t.Fatalf("tool counts: %+v", m)
	}
	if len(m.MCPServers) != 1 || m.MCPServers[0] != "devmap:connected" || !hasDevmapServer(m.MCPServers) {
		t.Fatalf("servers: %v", m.MCPServers)
	}
}

func TestParseStreamWithoutResultIsMarked(t *testing.T) {
	m := ParseStream(strings.NewReader(`{"type":"system","subtype":"init"}`))
	if m.SawResult || m.TotalTokens != 0 {
		t.Fatalf("%+v", m)
	}
}

func TestPooledGeometricMeanAndCI(t *testing.T) {
	mk := func(x, y float64) TaskStat {
		return TaskStat{Arms: map[string]ArmStat{"D": {Tokens: x, Runs: 1}, "V": {Tokens: y, Runs: 1}}}
	}
	ts := []TaskStat{mk(50, 100), mk(200, 100), mk(100, 100)}
	get := func(t TaskStat) (float64, float64, bool) { return t.Arms["D"].Tokens, t.Arms["V"].Tokens, true }
	e := pooled(ts, get)
	if e.Tasks != 3 || math.Abs(e.Ratio-1) > 1e-9 || e.TasksLess != 1 {
		t.Fatalf("%+v", e)
	}
	if !(e.Lo95 < 1 && e.Hi95 > 1) || e.LoAdj > e.Lo95 || e.HiAdj < e.Hi95 {
		t.Fatalf("CI should straddle 1 and the adjusted interval contain the 95%% one: %+v", e)
	}
	one := pooled(ts[:1], get)
	if one.Ratio != 0.5 || one.Lo95 != 0.5 || one.Hi95 != 0.5 || math.Abs(one.Saving-0.5) > 1e-9 {
		t.Fatalf("%+v", one)
	}
}

func row(task, arm string, rep int, pass bool, tokens int64, cost float64) Row {
	ex := "exercised"
	if arm == ArmV {
		ex = ""
	}
	return Row{Task: task, Stratum: "edit", Arm: arm, Rep: rep, Valid: true, Exercise: ex, Grade: Grade{Pass: pass}, Metrics: RunMetrics{TotalTokens: tokens, CostUSD: cost}}
}

func TestSummarizeUsesOnlyBothPassPairsForTheVerdict(t *testing.T) {
	var rows []Row
	// On every task E is half V's tokens when both pass; a cheap E failure
	// (rep 2) must not count as a saving.
	for i, task := range []string{"a", "b", "c", "d", "e", "f"} {
		for rep := 0; rep < 2; rep++ {
			rows = append(rows, row(task, ArmV, rep, true, int64(1000+i), 1), row(task, ArmE, rep, true, int64(500+i), 0.5), row(task, ArmF, rep, true, int64(1000+i), 1))
		}
		rows = append(rows, row(task, ArmV, 2, true, 1000, 1), row(task, ArmE, 2, false, 1, 0.001), row(task, ArmF, 2, true, 1000, 1))
	}
	s := summarize("t", rows)
	e := s.Estimates["all E/V tokens both-pass"]
	if e.Tasks != 6 || math.Abs(e.Ratio-0.5) > 0.01 {
		t.Fatalf("both-pass E/V: %+v", e)
	}
	if got := s.Verdicts["all E/V"]; !strings.Contains(got, "fewer tokens") || !strings.Contains(got, "pass-rate guard failed") {
		t.Fatalf("E lost a third of its passes, so the guard must refuse the claim: %q", got)
	}
	if got := s.Verdicts["all F/V"]; !strings.HasPrefix(got, "no detectable difference") {
		t.Fatalf("F equals V: %q", got)
	}
	if ex := s.Exercise[ArmE]; ex[0] != 18 || ex[1] != 18 {
		t.Fatalf("exercise counts %v", ex)
	}
}

func TestScheduleBalancesArmOrder(t *testing.T) {
	tasks := []Task{{ID: "a"}, {ID: "b"}, {ID: "c"}}
	for _, tc := range []struct {
		arms string
		reps int
	}{{"VDP", 6}, {"VPEF", 8}, {"VEF", 3}} {
		us := schedule(tasks, tc.reps, tc.arms)
		if len(us) != len(tasks)*tc.reps {
			t.Fatalf("%s: %d units, want %d", tc.arms, len(us), len(tasks)*tc.reps)
		}
		// per task: arm -> position -> count
		pos := map[string]map[string]map[int]int{}
		for _, u := range us {
			if len(u.order) != len(tc.arms) {
				t.Fatalf("%s: order %q is not a permutation", tc.arms, u.order)
			}
			if pos[u.task.ID] == nil {
				pos[u.task.ID] = map[string]map[int]int{}
			}
			for i, a := range u.order {
				if pos[u.task.ID][string(a)] == nil {
					pos[u.task.ID][string(a)] = map[int]int{}
				}
				pos[u.task.ID][string(a)][i]++
			}
		}
		want := tc.reps / len(tc.arms)
		for id, arms := range pos {
			for a, p := range arms {
				for i := 0; i < len(tc.arms); i++ {
					if p[i] != want {
						t.Fatalf("%s task %s: arm %s at position %d %d times, want %d", tc.arms, id, a, i, p[i], want)
					}
				}
			}
		}
	}
	if got := schedule(tasks, 2, "VD"); len(got) != 6 || got[0].order == got[3].order {
		t.Fatalf("two-arm schedule does not alternate: %+v", got)
	}
}

func TestDistinctiveLinesSkipsTestsAndComments(t *testing.T) {
	diff := "--- a/x.go\n+++ b/x.go\n+\treturn redactWatched(scrubber.Clean(text), privacy.Watched)\n+\t// a long comment line that should be skipped entirely\n-\t\tout = strings.ReplaceAll(out, v, \"[redacted]\")\n+short\n--- a/x_test.go\n+++ b/x_test.go\n+\tif got := redactWatched(c.text, c.watched); got != c.want {\n"
	a, r := distinctiveLines([]byte(diff))
	if len(a) != 1 || !strings.HasPrefix(a[0], "return redactWatched") {
		t.Fatalf("added: %q", a)
	}
	if len(r) != 1 || !strings.HasPrefix(r[0], "out = strings.ReplaceAll") {
		t.Fatalf("removed: %q", r)
	}
}

func TestDiffIdentifiers(t *testing.T) {
	diff := "+++ b/internal/app/discovery.go\n@@ -218,13 +218,7 @@ func (a *App) discover(ctx context.Context, e *runEntry) {\n+\t\treturn redactWatched(x)\n+++ b/internal/app/redact.go\n@@ -0,0 +1,49 @@\n+func redactWatched(text string, watched []string) string {\n+++ b/src/a.ts\n@@ -1,2 +1,3 @@ export function place(rows: Row[]) {\n+export async function settleVisible(path: string): void {\n+++ b/internal/app/redact_test.go\n@@ -1 +1 @@ func TestX(t *testing.T) {\n+func TestY(t *testing.T) {\n"
	d, c := diffIdentifiers([]byte(diff))
	if strings.Join(d, ",") != "redactWatched,settleVisible" {
		t.Fatalf("decls %v", d)
	}
	if strings.Join(c, ",") != "discover,place" {
		t.Fatalf("ctx %v", c)
	}
}

func TestMentionsDevmap(t *testing.T) {
	for _, c := range []string{"devmap search x", "~/.local/bin/dcgrep foo", "waylode-mcp call", "cd x && devmap impact y", "FOO=1 devmap status", "echo $(devmap paths)", "env A=b /usr/local/bin/devmap q"} {
		if !mentionsDevmap(c) {
			t.Errorf("%q not flagged", c)
		}
	}
	for _, c := range []string{"rg -n NewGitSession backend", "go test ./devcouncil/verify/", "go build ./cmd/devcouncil", "cat dc/devmap/devmap.go", "cargo test -p devmap-cli --manifest-path rust/devmap-cli/Cargo.toml", "ls rust/devmap-cli", "cd manvi && go test ./devcouncil/"} {
		if mentionsDevmap(c) {
			t.Errorf("%q flagged as a DevCouncil call", c)
		}
	}
}

// Three result events, shaped like the pilot transcript manvi-lease-owner.0.V
// (Claude Code 2.1.332): modelUsage and total_cost_usd are cumulative, num_turns
// and usage are per segment. Summing modelUsage across events (the pre-fix
// parser) reported 571,239 tokens for a session that used 223,973.
func TestParseStreamTakesCumulativeUsageFromTheLastResult(t *testing.T) {
	stream := strings.Join([]string{
		`{"type":"system","subtype":"init","model":"claude-sonnet-5-5","mcp_servers":[]}`,
		`{"type":"result","subtype":"success","total_cost_usd":0.0561737,"num_turns":8,"result":"first answer","usage":{"input_tokens":14,"cache_read_input_tokens":136332,"output_tokens":1480},"modelUsage":{"claude-sonnet-5-5":{"inputTokens":14,"cacheReadInputTokens":136332,"cacheCreationInputTokens":11085,"outputTokens":1480,"costUSD":0.0561737}}}`,
		`{"type":"system","subtype":"task_notification"}`,
		`{"type":"result","subtype":"success","total_cost_usd":0.1830592,"num_turns":2,"result":"second","usage":{"input_tokens":4,"cache_read_input_tokens":0,"output_tokens":437},"modelUsage":{"claude-sonnet-5-5":{"inputTokens":18,"cacheReadInputTokens":136332,"cacheCreationInputTokens":60088,"outputTokens":1917,"costUSD":0.1830592}}}`,
		`{"type":"result","subtype":"success","total_cost_usd":0.1884643,"num_turns":1,"result":"CALLER x y","usage":{"input_tokens":2,"cache_read_input_tokens":24836,"output_tokens":129},"modelUsage":{"claude-sonnet-5-5":{"inputTokens":20,"cacheReadInputTokens":161168,"cacheCreationInputTokens":60739,"outputTokens":2046,"costUSD":0.1884643}}}`,
	}, "\n")
	m := ParseStream(strings.NewReader(stream))
	if m.ResultEvents != 3 {
		t.Fatalf("result events = %d, want 3", m.ResultEvents)
	}
	if want := int64(20 + 161168 + 60739 + 2046); m.TotalTokens != want {
		t.Fatalf("total tokens = %d, want %d (last cumulative event)", m.TotalTokens, want)
	}
	if math.Abs(m.CostUSD-0.1884643) > 1e-9 {
		t.Fatalf("cost = %v, want the last cumulative 0.1884643", m.CostUSD)
	}
	if m.Turns != 11 {
		t.Fatalf("turns = %d, want 8+2+1", m.Turns)
	}
	if !strings.Contains(m.FinalText, "first answer") || !strings.Contains(m.FinalText, "CALLER x y") {
		t.Fatalf("final text must carry every result's text, got %q", m.FinalText)
	}
}

func TestLeaveOneRepoOutDropsEachRepositoryInTurn(t *testing.T) {
	mk := func(id string, x, y float64) TaskStat {
		return TaskStat{Task: id, Stratum: "edit", BothPass: map[string]BothPass{
			"E/V": {Pairs: 1, MeanTokX: x, MeanTokY: y},
			"F/V": {Pairs: 1, MeanTokX: x, MeanTokY: y},
		}}
	}
	stats := []TaskStat{mk("a1", 50, 100), mk("a2", 50, 100), mk("b1", 100, 100), mk("b2", 100, 100)}
	repoOf := map[string]string{"a1": "A", "a2": "A", "b1": "B", "b2": "B"}
	got := leaveOneRepoOut(stats, repoOf)
	if len(got) != 4 {
		t.Fatalf("want 2 comparisons x 2 repos, got %d: %v", len(got), sortedKeys(got))
	}
	if e := got["E/V without A"]; e.Tasks != 2 || math.Abs(e.Ratio-1) > 1e-9 {
		t.Fatalf("without A only B's tasks (ratio 1) remain, got %+v", e)
	}
	if e := got["E/V without B"]; e.Tasks != 2 || math.Abs(e.Ratio-0.5) > 1e-9 {
		t.Fatalf("without B only A's tasks (ratio 0.5) remain, got %+v", e)
	}
}

func TestAnswerLeakRefusesTheSharedClaudeTempRoot(t *testing.T) {
	c := &config{bench: "/h/.local/share/dc-agent-bench", devtools: "/h/Code/devtools"}
	leak := []string{
		`{"command":"grep -n x /private/tmp/claude-501/*/*/tasks/b2.output"}`,
		`{"file_path":"/tmp/claude-501/s/tasks/a.output"}`,
	}
	for _, in := range leak {
		if c.answerLeak([]string{in}) == "" {
			t.Fatalf("not flagged: %s", in)
		}
	}
	own := `{"file_path":"/h/.local/share/dc-agent-bench-work/V/task-sym/tmp/claude-501/s/tasks/a.output"}`
	if got := c.answerLeak([]string{own}); got != "" {
		t.Fatalf("the run's own temp root was flagged as %q", got)
	}
}

func TestApplyOverlayWritesSubstitutesAndDeletes(t *testing.T) {
	ov, root := t.TempDir(), t.TempDir()
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	must(os.MkdirAll(filepath.Join(ov, "@REPO@"), 0o755))
	must(os.WriteFile(filepath.Join(ov, "@REPO@", "CLAUDE.md"), []byte("lean"), 0o644))
	must(os.WriteFile(filepath.Join(ov, "@REPO@", ".mcp.json.@delete"), nil, 0o644))
	must(os.MkdirAll(filepath.Join(root, "Manvi"), 0o755))
	must(os.WriteFile(filepath.Join(root, "Manvi", "CLAUDE.md"), []byte("long"), 0o644))
	must(os.WriteFile(filepath.Join(root, "Manvi", ".mcp.json"), []byte("{}"), 0o644))
	must(applyOverlay(ov, root, "Manvi"))
	if b, _ := os.ReadFile(filepath.Join(root, "Manvi", "CLAUDE.md")); string(b) != "lean" {
		t.Fatalf("CLAUDE.md = %q, want the overlay's", b)
	}
	if _, err := os.Stat(filepath.Join(root, "Manvi", ".mcp.json")); !os.IsNotExist(err) {
		t.Fatalf(".mcp.json should be deleted, stat err = %v", err)
	}
}

func TestASavingIsNotClaimedWhenTunedAndHeldOutTasksDisagree(t *testing.T) {
	var rows []Row
	tuned := map[string]bool{}
	// Six tuned tasks where E uses a quarter of V's tokens, four held-out
	// tasks where it uses 1.2 times: the pool says "saving", the split says
	// the saving lives only where the wording was tuned.
	for i := 0; i < 10; i++ {
		task := fmt.Sprintf("t%d", i)
		e := int64(250)
		if i < 6 {
			tuned[task] = true
		} else {
			e = 1200
		}
		for rep := 0; rep < 3; rep++ {
			rows = append(rows, row(task, ArmV, rep, true, 1000+int64(rep), 1), row(task, ArmE, rep, true, e+int64(rep), 0.5))
		}
	}
	pooledOnly := summarize("t", rows)
	if got := pooledOnly.Verdicts["all E/V"]; !strings.HasPrefix(got, "SAVING") {
		t.Fatalf("precondition: the pool alone claims a saving: %q", got)
	}
	s := summarizeTuned("t", rows, tuned)
	if got := s.Verdicts["all E/V"]; !strings.HasPrefix(got, "no saving claimed: the tuned tasks") {
		t.Fatalf("tuned and held-out disagree, so no saving may be claimed: %q", got)
	}
	if e := s.Estimates["held-out E/V tokens both-pass"]; e.Tasks != 4 || e.Ratio < 1 {
		t.Fatalf("held-out estimate: %+v", e)
	}
}

func TestGradeCallersAcceptsAPathUnderAnExtraLeadingDirectory(t *testing.T) {
	ans := "CALLER runDevmap DevCouncil/backend/go_orchestrator/cmd/devcouncil/main.go\n" +
		"CALLER Run DevCouncil/backend/go_orchestrator/devcouncil/components/install.go\n" +
		"CALLER invokeIn DevCouncil/backend/go_orchestrator/dc/devmap/devmap.go\n"
	if g := GradeCallers(ans, key); !g.Pass {
		t.Fatalf("a repository-dir prefix must still match: %+v", g)
	}
	// A bare file name is still too little to identify the file.
	if g := GradeCallers("CALLER runDevmap x/main.go\n", key); g.Score != 0 {
		t.Fatalf("a different directory must not match: %+v", g)
	}
}

func TestGradeCallersAcceptsAVerifiedAliasOnce(t *testing.T) {
	k := &CallersKey{MinRecall: 1, Key: []Caller{
		{Name: "createWorkRefresh", Path: "src/lib/work/refresh.ts", Aliases: []string{"drain"}},
		{Name: "bounded", Path: "src/lib/workbench/taskActions.ts"},
	}}
	if g := GradeCallers("CALLER drain src/lib/work/refresh.ts\nCALLER bounded src/lib/workbench/taskActions.ts\n", k); !g.Pass || g.Score != 1 {
		t.Fatalf("an alias must hit its entry: %+v", g)
	}
	both := "CALLER drain src/lib/work/refresh.ts\nCALLER createWorkRefresh src/lib/work/refresh.ts\n"
	if g := GradeCallers(both, k); g.Score != 0.5 {
		t.Fatalf("name and alias are one entry, not two: %+v", g)
	}
	if g := GradeCallers("CALLER drain src/lib/work/load.ts\n", k); g.Score != 0 {
		t.Fatalf("an alias still needs the entry's path: %+v", g)
	}
}

func TestRegradeAnswersAppliesTheCurrentKeyToRecordedAnswers(t *testing.T) {
	task := Task{ID: "t", Kind: "nav", Callers: &CallersKey{MinRecall: 1, Key: []Caller{{Name: "outer", Path: "a/b.ts", Aliases: []string{"inner"}}}}}
	rows := []Row{
		{Task: "t", Valid: true, Metrics: RunMetrics{FinalText: "CALLER inner a/b.ts"}, Grade: Grade{Pass: false}},
		{Task: "t", Valid: false, Metrics: RunMetrics{FinalText: "CALLER inner a/b.ts"}, Grade: Grade{Pass: false}},
	}
	if err := regradeAnswers(&config{}, rows, []Task{task}); err != nil {
		t.Fatal(err)
	}
	if !rows[0].Grade.Pass {
		t.Fatalf("a valid row must be regraded: %+v", rows[0].Grade)
	}
	if rows[1].Grade.Pass {
		t.Fatalf("an invalid row keeps its grade: %+v", rows[1].Grade)
	}
}

func TestGradeEditRunsRegressionCmdAfterTestCmdPasses(t *testing.T) {
	bench := t.TempDir()
	root := t.TempDir()
	repo := filepath.Join(root, "Demo")
	if err := os.MkdirAll(filepath.Join(root, "home"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, "tmp"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{
		{"init", "-q"},
		{"config", "user.email", "bench@localhost"},
		{"config", "user.name", "bench"},
		{"commit", "-q", "--allow-empty", "-m", "init"},
	} {
		cmd := exec.Command("git", args...)
		cmd.Dir = repo
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	c := &config{bench: bench, testWall: 30 * time.Second}

	// Case 1: test_cmd passes, regression_cmd fails -> overall grade must fail.
	taskFailReg := Task{
		ID:            "t-reg-fail",
		Repo:          "Demo",
		Kind:          "edit",
		TestCmd:       []string{"sh", "-c", "echo bug-test-ok"},
		RegressionCmd: []string{"sh", "-c", "echo reg-suite-boom >&2; exit 1"},
	}
	g := c.gradeEdit(taskFailReg, root)
	if g.Pass || g.Score != 0 {
		t.Fatalf("expected gradeEdit to fail when regression_cmd fails, got %+v", g)
	}
	if g.RegressionPass {
		t.Fatalf("expected RegressionPass=false, got %+v", g)
	}
	if !strings.Contains(g.RegressionDetail, "reg-suite-boom") {
		t.Fatalf("expected RegressionDetail to include failure output, got %q", g.RegressionDetail)
	}
	if !isRegressionFail(g) {
		t.Fatalf("expected isRegressionFail(g) to be true, got false for %+v", g)
	}

	// Case 2: test_cmd passes and regression_cmd passes -> overall grade passes.
	taskPassBoth := Task{
		ID:            "t-reg-pass",
		Repo:          "Demo",
		Kind:          "edit",
		TestCmd:       []string{"sh", "-c", "echo bug-test-ok"},
		RegressionCmd: []string{"sh", "-c", "echo reg-suite-ok"},
	}
	g = c.gradeEdit(taskPassBoth, root)
	if !g.Pass || g.Score != 1 || !g.RegressionPass {
		t.Fatalf("expected gradeEdit to pass when both commands pass, got %+v", g)
	}
	if !strings.Contains(g.RegressionDetail, "reg-suite-ok") {
		t.Fatalf("expected RegressionDetail to include output, got %q", g.RegressionDetail)
	}

	// Case 3: test_cmd fails -> regression_cmd must not run.
	marker := filepath.Join(root, "reg-ran")
	taskFailTest := Task{
		ID:            "t-test-fail",
		Repo:          "Demo",
		Kind:          "edit",
		TestCmd:       []string{"sh", "-c", "echo bug-test-fail; exit 1"},
		RegressionCmd: []string{"sh", "-c", "touch " + marker},
	}
	g = c.gradeEdit(taskFailTest, root)
	if g.Pass || g.RegressionPass || g.RegressionDetail != "" {
		t.Fatalf("expected test_cmd failure without running regression_cmd, got %+v", g)
	}
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("regression_cmd ran even though test_cmd failed")
	}

	// Case 4: empty regression_cmd remains backward-compatible.
	taskNoReg := Task{
		ID:      "t-no-reg",
		Repo:    "Demo",
		Kind:    "edit",
		TestCmd: []string{"sh", "-c", "echo bug-test-ok"},
	}
	g = c.gradeEdit(taskNoReg, root)
	if !g.Pass || g.Score != 1 || g.RegressionPass || g.RegressionDetail != "" {
		t.Fatalf("expected backward-compatible pass without regression_cmd, got %+v", g)
	}
}

func TestSummarizeTunedAndReportIncludeWallTimeAndRegressionStats(t *testing.T) {
	mkRow := func(task, arm string, rep int, pass bool, regDetail string, tokens int64, cost, wallS float64) Row {
		ex := "exercised"
		if arm == ArmV {
			ex = ""
		}
		return Row{
			Task:     task,
			Stratum:  "edit",
			Arm:      arm,
			Rep:      rep,
			Valid:    true,
			Exercise: ex,
			WallS:    wallS,
			Grade: Grade{
				Pass:             pass,
				RegressionPass:   pass,
				RegressionDetail: regDetail,
			},
			Metrics: RunMetrics{TotalTokens: tokens, CostUSD: cost},
		}
	}

	var rows []Row
	for i, task := range []string{"t1", "t2", "t3", "t4"} {
		// Rep 0 and 1: both pass; E takes half the wall time of V (20s vs 40s, with small task offsets).
		vWall := 40.0 + float64(i)*2
		eWall := 20.0 + float64(i)
		for rep := 0; rep < 2; rep++ {
			rows = append(rows,
				mkRow(task, ArmV, rep, true, "ok", 1000, 1.0, vWall),
				mkRow(task, ArmE, rep, true, "ok", 500, 0.5, eWall),
			)
		}
		// Rep 2: V passes, E fails due to a regression (test_cmd passed, regression_cmd failed).
		rows = append(rows,
			mkRow(task, ArmV, 2, true, "ok", 1000, 1.0, vWall),
			mkRow(task, ArmE, 2, false, "FAIL: TestOther", 600, 0.6, eWall+10),
		)
	}

	// Add an untested non-edit task to verify tasks without regression checks do
	// not dilute RegressionDelta.
	rows = append(rows,
		Row{
			Task:    "nav-untested",
			Stratum: "callers",
			Arm:     ArmV,
			Rep:     0,
			Valid:   true,
			WallS:   10,
			Grade:   Grade{Pass: true},
			Metrics: RunMetrics{TotalTokens: 100, CostUSD: 0.1},
		},
		Row{
			Task:     "nav-untested",
			Stratum:  "callers",
			Arm:      ArmE,
			Rep:      0,
			Valid:    true,
			Exercise: "exercised",
			WallS:    10,
			Grade:    Grade{Pass: true},
			Metrics:  RunMetrics{TotalTokens: 100, CostUSD: 0.1},
		},
	)

	s := summarizeTuned("wall-test", rows, map[string]bool{"t1": true})
	if len(s.Tasks) != 5 {
		t.Fatalf("want 5 tasks, got %d", len(s.Tasks))
	}
	var t1 TaskStat
	for _, ts := range s.Tasks {
		if ts.Task == "t1" {
			t1 = ts
			break
		}
	}
	if math.Abs(t1.Arms[ArmV].WallS-40.0) > 1e-9 {
		t.Fatalf("t1 ArmV WallS = %v, want 40.0", t1.Arms[ArmV].WallS)
	}
	wantEWall := (20.0 + 20.0 + 30.0) / 3.0
	if math.Abs(t1.Arms[ArmE].WallS-wantEWall) > 1e-9 {
		t.Fatalf("t1 ArmE WallS = %v, want %v", t1.Arms[ArmE].WallS, wantEWall)
	}
	if t1.Arms[ArmE].RegressionChecked != 3 || t1.Arms[ArmE].RegressionFails != 1 || math.Abs(t1.Arms[ArmE].RegressionRate-1.0/3.0) > 1e-9 {
		t.Fatalf("t1 ArmE regression stats = checked %d fails %d rate %v, want 3, 1, and 1/3", t1.Arms[ArmE].RegressionChecked, t1.Arms[ArmE].RegressionFails, t1.Arms[ArmE].RegressionRate)
	}
	if t1.Arms[ArmV].RegressionChecked != 3 || t1.Arms[ArmV].RegressionFails != 0 || t1.Arms[ArmV].RegressionRate != 0 {
		t.Fatalf("t1 ArmV regression stats = checked %d fails %d rate %v, want 3, 0, and 0", t1.Arms[ArmV].RegressionChecked, t1.Arms[ArmV].RegressionFails, t1.Arms[ArmV].RegressionRate)
	}
	bp := t1.BothPass["E/V"]
	if bp.Pairs != 2 || math.Abs(bp.MeanWallX-20.0) > 1e-9 || math.Abs(bp.MeanWallY-40.0) > 1e-9 {
		t.Fatalf("t1 BothPass wall means: %+v", bp)
	}

	wallEst := s.Estimates["edit E/V wall_s"]
	if wallEst.Tasks != 4 || wallEst.Ratio <= 0 || wallEst.Ratio >= 1 {
		t.Fatalf("edit E/V wall_s estimate: %+v", wallEst)
	}
	if wallEst.LoAdj <= 0 || wallEst.LoAdj > wallEst.Lo95 || wallEst.Lo95 > wallEst.Ratio || wallEst.Ratio > wallEst.Hi95 || wallEst.Hi95 > wallEst.HiAdj || wallEst.HiAdj >= 1 {
		t.Fatalf("edit E/V wall_s CIs must be non-degenerate and bracket ratio: %+v", wallEst)
	}
	wallBP := s.Estimates["edit E/V wall_s both-pass"]
	if wallBP.Tasks != 4 || math.Abs(wallBP.Ratio-0.5) > 0.02 {
		t.Fatalf("edit E/V wall_s both-pass estimate: %+v", wallBP)
	}
	if wallBP.LoAdj <= 0 || wallBP.LoAdj > wallBP.Lo95 || wallBP.Lo95 > wallBP.Ratio || wallBP.Ratio > wallBP.Hi95 || wallBP.Hi95 > wallBP.HiAdj || wallBP.HiAdj >= 1 {
		t.Fatalf("both-pass wall_s CIs must be non-degenerate and bracket ratio: %+v", wallBP)
	}
	regDelta := s.RegressionDelta["all E/V"]
	if math.Abs(regDelta[0]-1.0/3.0) > 1e-9 {
		t.Fatalf("all E/V regression delta = %v, want +1/3 (untested nav task must not dilute)", regDelta)
	}

	md := report(s)
	for _, want := range []string{
		"all E/V wall_s",
		"all E/V wall_s both-pass",
		"## Regression rate difference (mean over tasks)",
		"| task | stratum | arm | runs | pass | reg fails | mean tokens | uncached | mean cost | mean wall (s) |",
	} {
		if !strings.Contains(md, want) {
			t.Fatalf("report missing %q:\n%s", want, md)
		}
	}
}

func TestPublishSanitizesRejectsSensitiveAndAnalyzesOffline(t *testing.T) {
	home := "/Users/testoperator"
	bench := filepath.Join(t.TempDir(), "dc-agent-bench")
	devtools := filepath.Join(home, "Code", "devtools")
	publishDir := filepath.Join(t.TempDir(), "results")
	tag := "edit-study-test"

	rawDir := filepath.Join(bench, "results", tag, "raw")
	if err := os.MkdirAll(rawDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(rawDir, "dc-lappi-hunk-bound.0.V.jsonl"), []byte(`{"secret":"raw"}`), 0o644); err != nil {
		t.Fatal(err)
	}

	tasksFile := filepath.Join(t.TempDir(), "tasks.json")
	if err := os.WriteFile(tasksFile, []byte(`{"pins":{"DevCouncil":"deadbeef"},"tasks":[{"id":"dc-lappi-hunk-bound","repo":"DevCouncil","kind":"edit","stratum":"edit","order":1}]}`), 0o644); err != nil {
		t.Fatal(err)
	}

	rows := []Row{
		{
			Tag:     tag,
			Task:    "dc-lappi-hunk-bound",
			Stratum: "edit",
			Rep:     0,
			Arm:     ArmV,
			Valid:   true,
			WallS:   45.2,
			Grade:   Grade{Pass: true, Score: 1, Detail: "ok in " + home + "/work", RegressionPass: true, RegressionDetail: "ok in " + devtools + "/DevCouncil"},
			Metrics: RunMetrics{TotalTokens: 1000, CostUSD: 0.25, FinalText: "edited " + bench + "-work/V/dc-lappi-hunk-bound/file.go"},
		},
		{
			Tag:      tag,
			Task:     "dc-lappi-hunk-bound",
			Stratum:  "edit",
			Rep:      0,
			Arm:      ArmE,
			Valid:    true,
			Exercise: "exercised",
			WallS:    30.1,
			Grade:    Grade{Pass: true, Score: 1, Detail: "ok", RegressionPass: true, RegressionDetail: "ok"},
			Metrics:  RunMetrics{TotalTokens: 800, CostUSD: 0.20, FinalText: "done"},
		},
	}

	c := &config{bench: bench, devtools: devtools, tasksFile: tasksFile, publishDir: publishDir, tag: tag}
	tasks, _, err := c.readTasks()
	if err != nil {
		t.Fatal(err)
	}
	dst := c.publishedResults()
	if err := exportPublished(c, rows, tasks, home, dst); err != nil {
		t.Fatalf("exportPublished failed: %v", err)
	}

	// raw/ must be omitted.
	if _, err := os.Stat(filepath.Join(dst, "raw")); !os.IsNotExist(err) {
		t.Fatalf("raw/ directory must not be published")
	}
	for _, name := range []string{"runs.jsonl", "summary.json", "REPORT.md"} {
		b, err := os.ReadFile(filepath.Join(dst, name))
		if err != nil {
			t.Fatalf("missing published %s: %v", name, err)
		}
		for _, forbidden := range []string{home, bench, devtools} {
			if strings.Contains(string(b), forbidden) {
				t.Fatalf("published %s still contains local path %q", name, forbidden)
			}
		}
	}

	// Re-running cmdAnalyze against committed results must regenerate artifacts
	// without bench or pristine clones.
	origSummary, err := os.ReadFile(filepath.Join(dst, "summary.json"))
	if err != nil {
		t.Fatal(err)
	}
	origReport, err := os.ReadFile(filepath.Join(dst, "REPORT.md"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(origReport), "Spent (tag rows): $0.45") {
		t.Fatalf("expected published REPORT.md to label spend as tag rows, got:\n%s", origReport)
	}
	if err := os.Remove(filepath.Join(dst, "summary.json")); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(filepath.Join(dst, "REPORT.md")); err != nil {
		t.Fatal(err)
	}
	offline := &config{
		bench:      filepath.Join(t.TempDir(), "nonexistent-bench"),
		devtools:   filepath.Join(t.TempDir(), "nonexistent-devtools"),
		tasksFile:  tasksFile,
		publishDir: publishDir,
		tag:        tag,
	}
	if err := cmdAnalyze(offline); err != nil {
		t.Fatalf("offline cmdAnalyze failed: %v", err)
	}
	gotSummary, err := os.ReadFile(filepath.Join(dst, "summary.json"))
	if err != nil {
		t.Fatalf("offline cmdAnalyze did not regenerate summary.json: %v", err)
	}
	gotReport, err := os.ReadFile(filepath.Join(dst, "REPORT.md"))
	if err != nil {
		t.Fatalf("offline cmdAnalyze did not regenerate REPORT.md: %v", err)
	}
	if string(gotSummary) != string(origSummary) {
		t.Fatalf("offline analyze summary.json differed from published summary.json")
	}
	if string(gotReport) != string(origReport) {
		t.Fatalf("offline analyze REPORT.md differed from published REPORT.md")
	}

	// Path traversal tag must be rejected by cmdAnalyze.
	badTagCfg := *offline
	badTagCfg.tag = "../escape"
	if err := cmdAnalyze(&badTagCfg); err == nil {
		t.Fatalf("expected cmdAnalyze to reject path-traversal tag")
	}

	// Symlinked destination directory and output files must be rejected.
	outside := t.TempDir()
	symDir := filepath.Join(t.TempDir(), "sym-dst")
	if err := os.Symlink(outside, symDir); err != nil {
		t.Fatal(err)
	}
	if err := exportPublished(c, rows, tasks, home, symDir); err == nil {
		t.Fatalf("expected exportPublished to reject symlinked destination directory")
	}
	fileSymDir := filepath.Join(t.TempDir(), "file-sym-dst")
	if err := os.MkdirAll(fileSymDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(filepath.Join(outside, "victim.md"), filepath.Join(fileSymDir, "REPORT.md")); err != nil {
		t.Fatal(err)
	}
	if err := exportPublished(c, rows, tasks, home, fileSymDir); err == nil {
		t.Fatalf("expected exportPublished to reject symlinked REPORT.md")
	}

	// Malformed JSONL lines must error instead of being silently dropped.
	badJSONL := filepath.Join(t.TempDir(), "truncated.jsonl")
	if err := os.WriteFile(badJSONL, []byte("{\"task\":\"ok\"}\n{\"task\":\"truncated\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, err := readRows(badJSONL); err == nil {
		t.Fatalf("expected readRows to fail on malformed/truncated JSONL row")
	}

	// Non-edit regrading must happen before runs.jsonl is serialized.
	navTasks := []Task{{ID: "nav-regrade", Repo: "DevCouncil", Kind: "nav", Stratum: "neutral", Facts: []Fact{{All: []string{"42"}}}}}
	navRow := Row{
		Tag:     tag,
		Task:    "nav-regrade",
		Stratum: "neutral",
		Rep:     0,
		Arm:     ArmV,
		Valid:   true,
		Grade:   Grade{Pass: false, Score: 0, Detail: "stale"},
		Metrics: RunMetrics{FinalText: "the answer is 42"},
	}
	regradeDst := filepath.Join(t.TempDir(), "regraded")
	if err := exportPublished(c, []Row{navRow}, navTasks, home, regradeDst); err != nil {
		t.Fatalf("exportPublished(navRow) failed: %v", err)
	}
	pubRows, err := readRows(filepath.Join(regradeDst, "runs.jsonl"))
	if err != nil {
		t.Fatal(err)
	}
	if len(pubRows) != 1 || !pubRows[0].Grade.Pass {
		t.Fatalf("expected published runs.jsonl to reflect regraded pass=true, got %+v", pubRows)
	}

	// Credentials must be rejected.
	credRow := rows[0]
	credRow.Grade.Detail = "leaked sk-ant-api03-abcdefghijklmnopqrstuvwxyz"
	if err := exportPublished(c, []Row{credRow}, tasks, home, filepath.Join(t.TempDir(), "bad-cred")); err == nil {
		t.Fatalf("expected exportPublished to reject row containing credential")
	}

	// Foreign unstripped operator home path must be rejected.
	foreignRow := rows[0]
	foreignRow.Grade.Detail = "path /Users/someoneelse/private/file.go"
	if err := exportPublished(c, []Row{foreignRow}, tasks, home, filepath.Join(t.TempDir(), "bad-home")); err == nil {
		t.Fatalf("expected exportPublished to reject row containing unstripped operator home path")
	}
}

func TestTasksJSONActiveEditTasksHaveRegressionCmd(t *testing.T) {
	c := &config{tasksFile: "tasks.json"}
	tasks, _, err := c.readTasks()
	if err != nil {
		t.Fatalf("readTasks(tasks.json): %v", err)
	}
	activeEdit := 0
	for _, task := range tasks {
		if task.Kind != "edit" {
			if len(task.RegressionCmd) != 0 {
				t.Errorf("non-edit task %s unexpectedly sets regression_cmd: %v", task.ID, task.RegressionCmd)
			}
			continue
		}
		activeEdit++
		if len(task.RegressionCmd) == 0 {
			t.Errorf("active edit task %s is missing regression_cmd", task.ID)
			continue
		}
		if task.RegressionCmd[0] == "go" {
			for _, arg := range task.RegressionCmd {
				if arg == "-run" {
					t.Errorf("Go task %s regression_cmd must not use -run: %v", task.ID, task.RegressionCmd)
				}
			}
		}
		if task.RegressionCmd[0] == "npx" {
			last := task.RegressionCmd[len(task.RegressionCmd)-1]
			if strings.HasSuffix(last, ".test.ts") {
				t.Errorf("TypeScript task %s regression_cmd must target a directory, not a single test file: %v", task.ID, task.RegressionCmd)
			}
		}
	}
	if activeEdit != 10 {
		t.Fatalf("expected 10 active edit tasks in tasks.json, got %d", activeEdit)
	}

	// Verify tasks-callers.json stays backward-compatible.
	callersCfg := &config{tasksFile: "tasks-callers.json"}
	callerTasks, _, err := callersCfg.readTasks()
	if err != nil {
		t.Fatalf("readTasks(tasks-callers.json): %v", err)
	}
	if len(callerTasks) == 0 {
		t.Fatalf("expected caller tasks in tasks-callers.json")
	}
	// Verify valid JSON round-trip of Grade with new fields.
	b, err := json.Marshal(Grade{Pass: false, Detail: "ok", RegressionPass: false, RegressionDetail: "FAIL"})
	if err != nil {
		t.Fatal(err)
	}
	var g Grade
	if err := json.Unmarshal(b, &g); err != nil {
		t.Fatal(err)
	}
	if !isRegressionFail(g) {
		t.Fatalf("expected round-tripped Grade to be recognized as regression fail: %+v", g)
	}
}
