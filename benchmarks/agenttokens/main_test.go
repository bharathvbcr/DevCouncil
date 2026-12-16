package main

import (
	"encoding/json/v2"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"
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

func TestArmGEnablesContextPackAndComparesAgainstVAndF(t *testing.T) {
	if !treated(ArmG) || !plugin(ArmG) || !agentBuild(ArmG) || !contextPackEnabled(ArmG) {
		t.Fatalf("ArmG must be treated+plugin+agentBuild+contextPackEnabled")
	}
	if contextPackEnabled(ArmV) || contextPackEnabled(ArmF) || contextPackEnabled(ArmR) {
		t.Fatalf("only ArmG should enable DEVMAP_EXP_CONTEXT_PACK")
	}
	cfg := defaultConfig()
	cfg.bench = t.TempDir()
	cfg.agentBin = filepath.Join(cfg.bench, "fake-devmap")
	if err := os.WriteFile(cfg.agentBin, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	hasExp := func(env []string) bool {
		for _, kv := range env {
			if kv == "DEVMAP_EXP_CONTEXT_PACK=1" {
				return true
			}
		}
		return false
	}
	envG, err := cfg.armEnv(ArmG, t.TempDir(), t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	if !hasExp(envG) {
		t.Fatalf("ArmG env missing DEVMAP_EXP_CONTEXT_PACK=1: %v", envG)
	}
	envF, err := cfg.armEnv(ArmF, t.TempDir(), t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	if hasExp(envF) {
		t.Fatalf("ArmF env must not set DEVMAP_EXP_CONTEXT_PACK=1: %v", envF)
	}

	rows := []Row{
		row("t1", ArmV, 1, true, 1000, 0.10),
		row("t1", ArmF, 1, true, 800, 0.08),
		row("t1", ArmG, 1, true, 600, 0.06),
	}
	s := summarize("exp-cp", rows)
	if _, ok := s.Estimates["all G/V tokens"]; !ok {
		t.Fatalf("expected all G/V tokens estimate in %+v", s.Estimates)
	}
	if _, ok := s.Estimates["all G/F tokens"]; !ok {
		t.Fatalf("expected all G/F tokens estimate in %+v", s.Estimates)
	}
}

func TestGradeCallersEnforcesMinPrecisionOnAmbiguousKeys(t *testing.T) {
	k := &CallersKey{
		MinRecall:    0.85,
		MinPrecision: 0.85,
		Key: []Caller{
			{Name: "heading", Path: "src/Renderer.ts"},
			{Name: "paragraph", Path: "src/Renderer.ts"},
		},
	}
	// Full recall, but 1 false positive (precision 2/3 = 0.67 < 0.85) must fail.
	noisy := "CALLER heading src/Renderer.ts\nCALLER paragraph src/Renderer.ts\nCALLER parseInlineMarkdown src/marked.ts\n"
	g := GradeCallers(noisy, k)
	if g.Pass {
		t.Fatalf("expected precision gate failure, got %+v", g)
	}
	if math.Abs(g.Recall-1.0) > 1e-9 || math.Abs(g.Precision-2.0/3.0) > 1e-9 {
		t.Fatalf("unexpected recall/precision: %+v", g)
	}
	if !strings.Contains(g.Detail, "precision 2/3") {
		t.Fatalf("detail missing precision summary: %s", g.Detail)
	}

	// Clean answer passes both recall and precision.
	clean := "CALLER heading src/Renderer.ts\nCALLER paragraph src/Renderer.ts\n"
	if g := GradeCallers(clean, k); !g.Pass || g.Precision != 1.0 || g.Recall != 1.0 {
		t.Fatalf("expected clean pass, got %+v", g)
	}
}

func TestDiffIdentifiersAndIsTestPathSupportRustAndPython(t *testing.T) {
	diff := "+++ b/src/click/core.py\n@@ -10,3 +10,5 @@ def make_parser(self, ctx):\n+    async def check_clash(name):\n+++ b/src/eval.rs\n@@ -20,2 +20,4 @@ pub(crate) fn matches_req(req: &VersionReq) {\n+pub(crate) async fn check_empty(s: &str) -> bool {\n+++ b/tests/test_options.py\n@@ -1 +1 @@ def test_old():\n+def test_new():\n"
	decls, ctx := diffIdentifiers([]byte(diff))
	if strings.Join(decls, ",") != "check_clash,check_empty" {
		t.Fatalf("decls = %v, want [check_clash check_empty]", decls)
	}
	if strings.Join(ctx, ",") != "make_parser,matches_req" {
		t.Fatalf("ctx = %v, want [make_parser matches_req]", ctx)
	}
	for _, p := range []string{"tests/test_options.py", "src/foo_test.py", "tests/test_version.rs", "src/foo_test.rs", "src/a.spec.ts"} {
		if !isTestPath(p) {
			t.Errorf("isTestPath(%q) = false, want true", p)
		}
	}
	for _, p := range []string{"src/click/core.py", "src/eval.rs", "src/Parser.ts"} {
		if isTestPath(p) {
			t.Errorf("isTestPath(%q) = true, want false", p)
		}
	}
}

func TestCheckPinsClonesFromRepoURLsWhenLocalAbsent(t *testing.T) {
	tmp := t.TempDir()
	remote := filepath.Join(tmp, "remote.git")
	if err := run("", nil, "git", "init", "-q", "-b", "main", remote); err != nil {
		t.Fatalf("git init: %v", err)
	}
	if err := os.WriteFile(filepath.Join(remote, "a.txt"), []byte("hi\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := run(remote, nil, "git", "-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "add", "a.txt"); err != nil {
		t.Fatal(err)
	}
	if err := run(remote, nil, "git", "-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"); err != nil {
		t.Fatal(err)
	}
	sha, err := output(remote, nil, "git", "rev-parse", "HEAD")
	if err != nil {
		t.Fatal(err)
	}
	c := &config{
		bench:    filepath.Join(tmp, "bench"),
		devtools: filepath.Join(tmp, "empty-devtools"),
	}
	if err := c.checkPins(map[string]string{"demo": sha}, map[string]string{"demo": remote}); err != nil {
		t.Fatalf("checkPins from repo_urls failed: %v", err)
	}
	got, err := output(c.pristine("demo"), nil, "git", "rev-parse", "HEAD")
	if err != nil || got != sha {
		t.Fatalf("pristine HEAD = %q (%v), want %q", got, err, sha)
	}
}

func TestThirdPartySubsetManifestIsValidAndCoversFourLanguages(t *testing.T) {
	b, err := os.ReadFile("tasks-thirdparty-subset.json")
	if err != nil {
		t.Fatalf("read tasks-thirdparty-subset.json: %v", err)
	}
	var doc struct {
		Pins     map[string]string `json:"pins"`
		RepoURLs map[string]string `json:"repo_urls"`
		Tasks    []Task            `json:"tasks"`
	}
	if err := json.Unmarshal(b, &doc); err != nil {
		t.Fatalf("unmarshal manifest: %v", err)
	}
	for _, repo := range []string{"cobra", "marked", "semver", "click"} {
		if len(doc.Pins[repo]) != 40 {
			t.Errorf("repo %s pin %q is not a 40-char immutable SHA", repo, doc.Pins[repo])
		}
		if !strings.HasPrefix(doc.RepoURLs[repo], "https://github.com/") {
			t.Errorf("repo %s url %q must be a public GitHub URL", repo, doc.RepoURLs[repo])
		}
	}
	if len(doc.Tasks) < 7 {
		t.Fatalf("expected at least 7 staged tasks, got %d", len(doc.Tasks))
	}
	for _, task := range doc.Tasks {
		if doc.Pins[task.Repo] == "" {
			t.Errorf("task %s references unpinned repo %s", task.ID, task.Repo)
		}
		if task.Kind == "nav" && (task.Callers == nil || len(task.Callers.Key) == 0 || task.Callers.MinPrecision <= 0) {
			t.Errorf("nav task %s must have non-empty callers key and MinPrecision > 0", task.ID)
		}
		if task.Kind == "edit" && (len(task.FixCommit) != 40 || len(task.TestCmd) == 0 || len(task.HiddenTests) == 0) {
			t.Errorf("edit task %s must have 40-char fix_commit, hidden_tests, and test_cmd", task.ID)
		}
	}
}

func TestDiscoveryStratumWallTimeAndThirdPartyLeaveOneRepoOut(t *testing.T) {
	mkRow := func(task, arm string, rep int, pass bool, tokens int64, cost, wall float64) Row {
		ex := "exercised"
		if arm == ArmV {
			ex = ""
		}
		return Row{
			Task: task, Stratum: "discovery", Arm: arm, Rep: rep, Valid: true,
			Exercise: ex, WallS: wall, Grade: Grade{Pass: pass},
			Metrics: RunMetrics{TotalTokens: tokens, CostUSD: cost},
		}
	}
	var rows []Row
	repoOf := map[string]string{
		"dc-own":   "DevCouncil", // author-owned: must be excluded from third-party headline
		"gr-tuned": "goreleaser", // tuned: must be excluded from held-out third-party headline
		"gr-held":  "goreleaser",
		"hn-held":  "hono",
		"pd-held":  "pdm",
	}
	tuned := map[string]bool{"gr-tuned": true}
	for id := range repoOf {
		for rep := 0; rep < 3; rep++ {
			rows = append(rows,
				mkRow(id, ArmV, rep, true, 1000, 0.50, 40.0),
				mkRow(id, ArmR, rep, true, 800, 0.40, 30.0),
			)
		}
	}
	s := summarizeTuned("discovery-test", rows, tuned)
	s.LeaveOneRepoOut = leaveOneRepoOut(s.Tasks, repoOf)
	s.ThirdPartyLeaveOneRepoOut = thirdPartyLeaveOneRepoOut(s.Tasks, repoOf, tuned)

	if e := s.Estimates["discovery R/V wall both-pass"]; e.Tasks != 5 || math.Abs(e.Ratio-0.75) > 1e-6 {
		t.Fatalf("wall both-pass ratio: %+v", e)
	}
	if _, ok := s.Verdicts["discovery R/V"]; !ok {
		t.Fatalf("missing discovery R/V verdict: %v", s.Verdicts)
	}
	if _, ok := s.Verdicts["held-out R/V"]; !ok {
		t.Fatalf("missing held-out R/V verdict: %v", s.Verdicts)
	}
	// ThirdPartyLeaveOneRepoOut must only include goreleaser, hono, pdm (3 repos)
	// and never DevCouncil or gr-tuned, so leaving one repo out leaves 2 held-out tasks.
	if len(s.ThirdPartyLeaveOneRepoOut) != 3 {
		t.Fatalf("want 3 third-party leave-one-repo-out entries, got %d: %v", len(s.ThirdPartyLeaveOneRepoOut), sortedKeys(s.ThirdPartyLeaveOneRepoOut))
	}
	for k, e := range s.ThirdPartyLeaveOneRepoOut {
		if strings.Contains(k, "DevCouncil") {
			t.Fatalf("author-owned repo leaked into third-party leave-one-repo-out: %s", k)
		}
		if e.Tasks != 2 {
			t.Fatalf("%s: want 2 remaining held-out third-party tasks, got %d", k, e.Tasks)
		}
	}
	md := report(s)
	if !strings.Contains(md, "Third-party held-out leave one repository out") || !strings.Contains(md, "wall s") {
		t.Fatalf("report missing third-party LORO or wall time column")
	}
}

func TestArmRRefusesPromptSuffixHacks(t *testing.T) {
	c := &config{promptSuffix: "Use devmap ask first."}
	r := c.runOne(Task{ID: "t1", Stratum: "discovery"}, 0, ArmR, "VR")
	if !strings.Contains(r.Halt, "prompt-suffix") {
		t.Fatalf("expected ArmR to halt on prompt-suffix hack, got halt=%q", r.Halt)
	}
}

func TestIsTestPathCoversMultiLanguageConventions(t *testing.T) {
	for _, p := range []string{
		"internal/pipe/mcp/mcp_test.go",
		"src/middleware/etag/index.test.ts",
		"src/middleware/etag/index.spec.ts",
		"tests/models/test_marker.py",
		"pkg/test_foo.py",
		"pkg/foo_test.py",
		"src/foo_test.rs",
	} {
		if !isTestPath(p) {
			t.Errorf("expected %q to be recognized as a test path", p)
		}
	}
	for _, p := range []string{
		"internal/pipe/mcp/mcp.go",
		"src/middleware/etag/index.ts",
		"src/pdm/models/markers.py",
		"src/formatter/parser.rs",
	} {
		if isTestPath(p) {
			t.Errorf("expected %q NOT to be recognized as a test path", p)
		}
	}
}
