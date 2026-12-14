package main

import (
	"encoding/json/v2"
	"errors"
	"fmt"
	"math"
	"os"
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

func TestArmABCConfigWiringAndPublishableRepsGuard(t *testing.T) {
	c := defaultConfig()
	c.arms = "A,B,C"
	if got := strings.Join(c.armList(), ""); got != "ABC" {
		t.Fatalf("armList(A,B,C) = %q, want ABC", got)
	}
	c.arms = "CBA"
	if got := strings.Join(c.armList(), ""); got != "ABC" {
		t.Fatalf("armList(CBA) = %q, want canonical ABC", got)
	}
	if !isRawControl(ArmA) || !isRawControl(ArmC) || isRawControl(ArmB) {
		t.Fatalf("raw control classification wrong: A=%v B=%v C=%v", isRawControl(ArmA), isRawControl(ArmB), isRawControl(ArmC))
	}
	if treated(ArmA) || treated(ArmC) || !treated(ArmB) {
		t.Fatalf("treated classification wrong: A=%v B=%v C=%v", treated(ArmA), treated(ArmB), treated(ArmC))
	}
	if !isNativeLoop(ArmB) || isNativeLoop(ArmA) || isNativeLoop(ArmC) {
		t.Fatalf("native loop classification wrong")
	}

	task := Task{Prompt: "terse prompt", ElaboratedPrompt: "elaborated prompt"}
	if got := task.PromptForArm(ArmA); got != "terse prompt" {
		t.Fatalf("Arm A prompt = %q", got)
	}
	if got := task.PromptForArm(ArmB); got != "terse prompt" {
		t.Fatalf("Arm B prompt = %q", got)
	}
	if got := task.PromptForArm(ArmC); got != "elaborated prompt" {
		t.Fatalf("Arm C prompt = %q", got)
	}

	// Publishable campaign must require -reps >= 3.
	c.tag = "native-abc-v1"
	c.publishable = true
	c.reps = 2
	if err := c.validateRunConfig(); err == nil || !strings.Contains(err.Error(), "requires -reps >= 3") {
		t.Fatalf("expected reps >= 3 refusal, got: %v", err)
	}
	c.reps = 3
	if err := c.validateRunConfig(); err != nil {
		t.Fatalf("reps=3 publishable campaign should pass: %v", err)
	}
	// Pilot tags may use reps=1.
	c.tag = "pilot"
	c.reps = 1
	if err := c.validateRunConfig(); err != nil {
		t.Fatalf("pilot tag with reps=1 should pass: %v", err)
	}
	// Schedule with ABC and 3 reps must interleave every arm across all 3 positions.
	tasks := []Task{{ID: "t1"}, {ID: "t2"}, {ID: "t3"}}
	us := schedule(tasks, 3, ABCArms)
	if len(us) != 9 {
		t.Fatalf("schedule len = %d, want 9", len(us))
	}
	perTaskOrders := map[string]map[string]bool{}
	for _, u := range us {
		if perTaskOrders[u.task.ID] == nil {
			perTaskOrders[u.task.ID] = map[string]bool{}
		}
		perTaskOrders[u.task.ID][u.order] = true
	}
	for _, task := range tasks {
		orders := perTaskOrders[task.ID]
		if len(orders) != 3 || !orders["ABC"] || !orders["BCA"] || !orders["CAB"] {
			t.Fatalf("task %s orders = %v, want all 3 rotations (ABC, BCA, CAB)", task.ID, orders)
		}
	}
}

func TestArmBFatalCLICrashNeverCountsAsCleanPass(t *testing.T) {
	// Legacy OptionInfo crash signature must be classified as fatal crash.
	vCrash := parseVerifyOutput("devcouncil verify", "", "AttributeError: 'OptionInfo' object has no attribute 'expanduser'", 1, errors.New("exit status 1"))
	if !vCrash.FatalCrash || vCrash.Verdict != "error" {
		t.Fatalf("expected fatal crash error, got %+v", vCrash)
	}
	r := Row{Arm: ArmB, Valid: true, Grade: Grade{Pass: true, Score: 1.0}}
	classifyArmBOutcome(&r, vCrash)
	if r.Valid || r.Grade.Pass || r.Grade.Score != 0 || r.Invalid == "" {
		t.Fatalf("fatal crash must invalidate run and zero pass/score, got %+v", r)
	}

	// Non-zero exit without structured verdict is also a fatal crash.
	vExit := parseVerifyOutput("dcverify", "unexpected failure", "", 2, errors.New("exit status 2"))
	if !vExit.FatalCrash || vExit.Verdict != "error" {
		t.Fatalf("exit=2 without verdict must be fatal crash, got %+v", vExit)
	}

	// Structured blocked verdict with exit=1 is a legitimate blocked verdict, not a crash.
	vBlocked := parseVerifyOutput("dcverify", `{"verdict":"blocked"}`, "", 1, errors.New("exit status 1"))
	if vBlocked.FatalCrash || vBlocked.Verdict != "blocked" {
		t.Fatalf("structured blocked verdict misclassified: %+v", vBlocked)
	}
	rBlocked := Row{Arm: ArmB, Valid: true, Grade: Grade{Pass: false, Score: 0}}
	classifyArmBOutcome(&rBlocked, vBlocked)
	if !rBlocked.Valid || rBlocked.Verify.Verdict != "blocked" {
		t.Fatalf("valid blocked verdict should remain valid: %+v", rBlocked)
	}

	// Clean pass verdict.
	vPass := parseVerifyOutput("dcverify", `{"verdict":"passed"}`, "", 0, nil)
	if vPass.FatalCrash || vPass.Verdict != "passed" {
		t.Fatalf("clean pass misclassified: %+v", vPass)
	}

	// dcverify ok:true with blocking findings must be classified as blocked, not passed.
	vBlockingFindings := parseVerifyOutput("dcverify", `{"ok":true,"findings":[{"gate":"rigor","severity":"blocking","message":"stub detected"}]}`, "", 0, nil)
	if vBlockingFindings.FatalCrash || vBlockingFindings.Verdict != "blocked" {
		t.Fatalf("dcverify ok:true with blocking findings misclassified: %+v", vBlockingFindings)
	}

	// dcverify ok:true with no blocking findings is a clean pass.
	vCleanFindings := parseVerifyOutput("dcverify", `{"ok":true,"findings":[{"gate":"rigor","severity":"advisory","message":"note"}]}`, "", 0, nil)
	if vCleanFindings.FatalCrash || vCleanFindings.Verdict != "passed" {
		t.Fatalf("dcverify ok:true with only advisory findings misclassified: %+v", vCleanFindings)
	}

	// Exit 0 with unrecognized/empty output must be classified as error, not passed.
	vUnknown := parseVerifyOutput("dcverify", `{"hello":"world"}`, "", 0, nil)
	if !vUnknown.FatalCrash || vUnknown.Verdict != "error" {
		t.Fatalf("unrecognized output on exit 0 must be error/fatal, got %+v", vUnknown)
	}
}

func TestRunNativeVerifyPipesDiffAndRunsBothVerifiers(t *testing.T) {
	tmp := t.TempDir()
	repoDir := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(filepath.Join(repoDir, ".devcouncil"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(tmp, "home"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(tmp, "tmp"), 0o755); err != nil {
		t.Fatal(err)
	}
	// Initialize a tiny git repo with an uncommitted change.
	for _, args := range [][]string{
		{"init", "-q"},
		{"config", "user.email", "test@example.com"},
		{"config", "user.name", "Test"},
	} {
		if err := run(repoDir, nil, "git", args...); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(repoDir, "a.txt"), []byte("before\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := run(repoDir, nil, "git", "add", "a.txt"); err != nil {
		t.Fatal(err)
	}
	if err := run(repoDir, nil, "git", "commit", "-q", "-m", "init"); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repoDir, "a.txt"), []byte("after\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// Stub dcverify: asserts stdin contains "+after", emits blocking finding.
	dcverifyStub := filepath.Join(tmp, "dcverify-stub")
	dcverifyScript := "#!/bin/sh\nDIFF=$(cat)\ncase \"$DIFF\" in\n  *\"+after\"*) printf '{\"ok\":true,\"findings\":[{\"severity\":\"blocking\",\"message\":\"found\"}]}\\n';;\n  *) printf '{\"ok\":false,\"error\":\"empty diff\"}\\n'; exit 2;;\nesac\n"
	if err := os.WriteFile(dcverifyStub, []byte(dcverifyScript), 0o755); err != nil {
		t.Fatal(err)
	}
	// Stub devcouncil: emits passed verdict.
	devcouncilStub := filepath.Join(tmp, "devcouncil-stub")
	devcouncilScript := "#!/bin/sh\nprintf '{\"verdict\":\"passed\"}\\n'\n"
	if err := os.WriteFile(devcouncilStub, []byte(devcouncilScript), 0o755); err != nil {
		t.Fatal(err)
	}
	// Stub devmap for armBin linking.
	devmapStub := filepath.Join(tmp, "devmap-stub")
	if err := os.WriteFile(devmapStub, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}

	c := defaultConfig()
	c.bench = filepath.Join(tmp, "bench")
	c.agentBin = devmapStub
	c.dcverifyBin = dcverifyStub
	c.devcouncilBin = devcouncilStub
	c.testWall = 10 * time.Second

	v := c.runNativeVerify(Task{ID: "t-1", Repo: "repo"}, tmp, ArmB)
	if v.FatalCrash || v.Verdict != "blocked" {
		t.Fatalf("expected combined blocked verdict from devcouncil+dcverify, got %+v", v)
	}
	if !strings.Contains(v.Tool, "devcouncil verify") || !strings.Contains(v.Tool, "dcverify") {
		t.Fatalf("expected both verifier tools in Tool=%q", v.Tool)
	}
}

func TestArmBFatalCrashCountsInPassRateAndDefectRecallIsExact(t *testing.T) {
	rows := []Row{
		// Task t1: Arm B has 1 clean pass, 1 fatal crash, 1 false positive (passed verdict on failed grade), 1 true negative (blocked on failed grade)
		{Task: "t1", Stratum: "edit", Arm: ArmB, Rep: 0, Valid: true, WallS: 20, Grade: Grade{Pass: true, Score: 1}, Verify: &VerifyResult{Verdict: "passed"}},
		{Task: "t1", Stratum: "edit", Arm: ArmB, Rep: 1, Valid: false, WallS: 20, Grade: Grade{Pass: false, Score: 0}, Verify: &VerifyResult{Verdict: "error", FatalCrash: true}},
		{Task: "t1", Stratum: "edit", Arm: ArmB, Rep: 2, Valid: true, WallS: 20, Grade: Grade{Pass: false, Score: 0}, Verify: &VerifyResult{Verdict: "passed"}},
		{Task: "t1", Stratum: "edit", Arm: ArmB, Rep: 3, Valid: true, WallS: 20, Grade: Grade{Pass: false, Score: 0}, Verify: &VerifyResult{Verdict: "blocked"}},
		{Task: "t1", Stratum: "edit", Arm: ArmB, Rep: 4, Valid: true, WallS: 20, Grade: Grade{Pass: true, Score: 1}, Verify: &VerifyResult{Verdict: "blocked"}},
	}
	s := summarize("crash-recall-test", rows)
	// Pass rate must include the fatal crash in denominator: 2 passes / 5 graded = 0.40 (not 2/4 = 0.50).
	ov := s.ArmSummary[ArmB]
	if ov.Graded != 5 || ov.FatalCrashes != 1 || math.Abs(ov.PassRate-0.4) > 1e-9 {
		t.Fatalf("Arm B overview = %+v, want Graded=5 FatalCrashes=1 PassRate=0.4", ov)
	}
	// Calibration: TP=1, FP=1, TN=1, FN=1 -> Precision = 1/2 = 0.5, Recall = TN/(TN+FP) = 1/2 = 0.5 (defect recall), FatalCrashes = 1.
	cal := s.Calibration
	if cal == nil || cal.FatalCrashes != 1 || cal.TotalNonError != 4 {
		t.Fatalf("calibration = %+v", cal)
	}
	if math.Abs(cal.Precision-0.5) > 1e-9 || math.Abs(cal.Recall-0.5) > 1e-9 || math.Abs(cal.DefectRecall-0.5) > 1e-9 {
		t.Fatalf("expected precision=0.5 recall=0.5 defect_recall=0.5, got %+v", cal)
	}
}

func TestSummarizeABCCalibrationWallTimeAndCI(t *testing.T) {
	mkABC := func(task, arm string, rep int, pass bool, wallS float64, tokens int64, cost float64, verdict string, fatal bool) Row {
		score := 0.0
		if pass {
			score = 1.0
		}
		r := Row{
			Task:    task,
			Stratum: "edit",
			Arm:     arm,
			Rep:     rep,
			Valid:   !fatal,
			WallS:   wallS,
			Grade:   Grade{Pass: pass, Score: score},
			Metrics: RunMetrics{TotalTokens: tokens, CostUSD: cost},
		}
		if arm == ArmB {
			r.Exercise = "exercised"
			r.Verify = &VerifyResult{Verdict: verdict, FatalCrash: fatal}
		}
		return r
	}

	var rows []Row
	tasks := []string{"dc-1", "dc-2", "gp-1", "gp-2"}
	repoOf := map[string]string{"dc-1": "DevCouncil", "dc-2": "DevCouncil", "gp-1": "GitPulse", "gp-2": "GitPulse"}
	for _, id := range tasks {
		for rep := 0; rep < 3; rep++ {
			// Arm A: passes 1/3 reps (0.333), 30s, $0.50
			rows = append(rows, mkABC(id, ArmA, rep, rep == 0, 30, 10000, 0.50, "", false))
			// Arm C: passes 2/3 reps (0.667), 35s, $0.60
			rows = append(rows, mkABC(id, ArmC, rep, rep < 2, 35, 11000, 0.60, "", false))
			// Arm B: passes 3/3 reps on dc-1/dc-2/gp-1; on gp-2 rep 2 fails & is blocked; rep 1 on gp-2 is incomplete
			bPass := !(id == "gp-2" && rep == 2)
			verdict := "passed"
			if id == "gp-2" && rep == 2 {
				verdict = "blocked"
			} else if id == "gp-2" && rep == 1 {
				verdict = "incomplete"
			}
			rows = append(rows, mkABC(id, ArmB, rep, bPass, 45, 12000, 0.75, verdict, false))
		}
	}

	s := summarize("native-abc-test", rows)
	s.LeaveOneRepoOut = leaveOneRepoOut(s.Tasks, repoOf)
	s.LeaveOneRepoOutPassDelta = leaveOneRepoOutPassDelta(s.Tasks, repoOf)

	if s.Repeats != 3 {
		t.Fatalf("Repeats = %d, want 3", s.Repeats)
	}
	if strings.Join(s.Arms, "") != "ABC" {
		t.Fatalf("Arms = %v, want [A B C]", s.Arms)
	}

	// Pass-rate delta B vs A: B mean = 11/12 (0.9167), A mean = 4/12 (0.3333), delta = +0.5833
	ba := s.PassDelta["all B/A"]
	if math.Abs(ba[0]-(11.0/12.0-4.0/12.0)) > 1e-6 {
		t.Fatalf("all B/A pass delta = %+v, want ~+0.583", ba)
	}
	expectedBoot := bootstrap([]float64{2.0 / 3.0, 2.0 / 3.0, 2.0 / 3.0, 1.0 / 3.0}, 2, mean)
	if math.Abs(ba[1]-quantile(expectedBoot, 0.025)) > 1e-9 || math.Abs(ba[2]-quantile(expectedBoot, 0.975)) > 1e-9 {
		t.Fatalf("all B/A 95%% CI = [%v, %v], want [%v, %v]", ba[1], ba[2], quantile(expectedBoot, 0.025), quantile(expectedBoot, 0.975))
	}
	if ba[1] <= 0 || ba[0] < ba[1] || ba[0] > ba[2] {
		t.Fatalf("all B/A 95%% CI should bracket estimate and be strictly positive: %+v", ba)
	}
	// B vs C: B mean = 11/12, C mean = 8/12, delta = +0.25
	bc := s.PassDelta["all B/C"]
	if math.Abs(bc[0]-(11.0/12.0-8.0/12.0)) > 1e-6 {
		t.Fatalf("all B/C pass delta = %+v, want ~+0.25", bc)
	}

	// Wall-time aggregation: Arm A = 30s, Arm B = 45s -> delta = +15s, ratio = 1.5
	if math.Abs(s.ArmSummary[ArmA].MeanWallS-30) > 1e-9 || math.Abs(s.ArmSummary[ArmB].MeanWallS-45) > 1e-9 {
		t.Fatalf("wall time summary: A=%+v B=%+v", s.ArmSummary[ArmA], s.ArmSummary[ArmB])
	}
	wd := s.WallDelta["all B/A"]
	if math.Abs(wd[0]-15) > 1e-9 {
		t.Fatalf("all B/A wall delta = %+v, want +15", wd)
	}
	wr := s.Estimates["all B/A wall_s"]
	if math.Abs(wr.Ratio-1.5) > 1e-6 {
		t.Fatalf("all B/A wall ratio = %+v, want 1.5", wr)
	}

	// Verdict calibration: 12 non-error runs: 10 TP (passed & pass), 0 FP, 1 TN (blocked & fail), 0 FN, 1 incomplete-under
	if s.Calibration == nil {
		t.Fatal("expected non-nil verdict calibration")
	}
	c := s.Calibration
	if c.FatalCrashes != 0 || c.TotalNonError != 12 || c.TruePositives != 10 || c.TrueNegatives != 1 || c.IncompleteUnder != 1 {
		t.Fatalf("calibration counts unexpected: %+v", c)
	}
	if math.Abs(c.Precision-1.0) > 1e-9 || math.Abs(c.Recall-1.0) > 1e-9 || math.Abs(c.DecisiveAccuracy-1.0) > 1e-9 {
		t.Fatalf("calibration precision/recall/acc unexpected: %+v", c)
	}
	if math.Abs(c.IncompleteRate-1.0/12.0) > 1e-9 {
		t.Fatalf("incomplete rate = %v, want 1/12", c.IncompleteRate)
	}

	// Leave-one-repo-out sensitivity checks must cover both B/A and B/C for both repos.
	for _, k := range []string{"B/A without DevCouncil", "B/A without GitPulse", "B/C without DevCouncil", "B/C without GitPulse"} {
		if _, ok := s.LeaveOneRepoOutPassDelta[k]; !ok {
			t.Fatalf("missing leave-one-repo-out pass delta key %q (have %v)", k, sortedKeys(s.LeaveOneRepoOutPassDelta))
		}
	}

	// Report must include verdict calibration and wall-clock sections.
	md := report(s)
	for _, want := range []string{"Arm B verdict calibration", "Wall-clock difference", "Leave one repository out (pass-rate delta)", "Fatal CLI crashes:** 0"} {
		if !strings.Contains(md, want) {
			t.Errorf("report missing %q", want)
		}
	}
}

func TestTasksJSONCoversGoTypeScriptRustAndArmCPrompts(t *testing.T) {
	b, err := os.ReadFile("tasks.json")
	if err != nil {
		t.Fatal(err)
	}
	var doc struct {
		Pins  map[string]string `json:"pins"`
		Tasks []Task            `json:"tasks"`
	}
	if err := json.Unmarshal(b, &doc); err != nil {
		t.Fatal(err)
	}
	editLangs := map[string]int{}
	for _, task := range doc.Tasks {
		if task.Dropped != "" {
			continue
		}
		if task.Language == "" {
			t.Errorf("task %s missing language", task.ID)
		}
		if strings.TrimSpace(task.ElaboratedPrompt) == "" {
			t.Errorf("task %s missing elaborated_prompt for Arm C", task.ID)
		}
		if task.Kind == "edit" {
			editLangs[task.Language]++
		}
	}
	for _, lang := range []string{"go", "typescript", "rust"} {
		if editLangs[lang] == 0 {
			t.Errorf("tasks.json must have at least one live %s edit task (got %v)", lang, editLangs)
		}
	}
}
