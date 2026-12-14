package main

import (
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

func makeFakeBin(t *testing.T, dir, name, content string) (string, string) {
	t.Helper()
	p := filepath.Join(dir, name)
	if err := os.WriteFile(p, []byte(content), 0o755); err != nil {
		t.Fatal(err)
	}
	sha, err := hashFile(p)
	if err != nil {
		t.Fatal(err)
	}
	return p, sha
}

func TestBuildBinIsolatesControlAndLinksGateBinaries(t *testing.T) {
	bins := t.TempDir()
	baseBin, baseSHA := makeFakeBin(t, bins, "devmap-base", "#!/bin/sh\necho base\n")
	agentBin, agentSHA := makeFakeBin(t, bins, "devmap-agent", "#!/bin/sh\necho agent\n")
	dcBin, dcSHA := makeFakeBin(t, bins, "devcouncil", "#!/bin/sh\necho dc\n")
	verBin, verSHA := makeFakeBin(t, bins, "dcverify", "#!/bin/sh\necho ver\n")
	stBin, stSHA := makeFakeBin(t, bins, "dcstore", "#!/bin/sh\necho st\n")

	c := &config{
		bench:         t.TempDir(),
		baseBin:       baseBin,
		baseSHA:       baseSHA,
		agentBin:      agentBin,
		agentSHA:      agentSHA,
		devcouncilBin: dcBin,
		devcouncilSHA: dcSHA,
		dcverifyBin:   verBin,
		dcverifySHA:   verSHA,
		dcstoreBin:    stBin,
		dcstoreSHA:    stSHA,
	}

	// Pre-plant a stale devcouncil symlink in V's bin dir to verify removal.
	vDir := filepath.Join(c.bench, "bin", ArmV)
	if err := os.MkdirAll(vDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(dcBin, filepath.Join(vDir, "devcouncil")); err != nil {
		t.Fatal(err)
	}

	if _, err := c.buildBin(ArmV); err != nil {
		t.Fatalf("buildBin(V): %v", err)
	}
	for _, name := range devcouncilBinNames {
		if _, err := os.Lstat(filepath.Join(vDir, name)); !os.IsNotExist(err) {
			t.Fatalf("ArmV must not contain %s, stat err=%v", name, err)
		}
	}

	dDir, err := c.buildBin(ArmD)
	if err != nil {
		t.Fatalf("buildBin(D): %v", err)
	}
	if got, err := os.Readlink(filepath.Join(dDir, "devmap")); err != nil || got != baseBin {
		t.Fatalf("ArmD devmap link = %q (%v), want %q", got, err, baseBin)
	}
	for _, name := range []string{"devcouncil", "dcverify", "dcstore"} {
		if _, err := os.Lstat(filepath.Join(dDir, name)); !os.IsNotExist(err) {
			t.Fatalf("ArmD must not contain %s, stat err=%v", name, err)
		}
	}

	for _, arm := range []string{ArmA, ArmG} {
		gDir, err := c.buildBin(arm)
		if err != nil {
			t.Fatalf("buildBin(%s): %v", arm, err)
		}
		want := map[string]string{
			"devmap":     agentBin,
			"devcouncil": dcBin,
			"dcverify":   verBin,
			"dcstore":    stBin,
		}
		for name, target := range want {
			if got, err := os.Readlink(filepath.Join(gDir, name)); err != nil || got != target {
				t.Fatalf("arm %s %s link = %q (%v), want %q", arm, name, got, err, target)
			}
		}
	}
}

func TestCheckPinVerifiesAllGateBinaries(t *testing.T) {
	bins := t.TempDir()
	agentBin, agentSHA := makeFakeBin(t, bins, "devmap-agent", "devmap-v1")
	dcBin, dcSHA := makeFakeBin(t, bins, "devcouncil", "dc-v1")
	verBin, verSHA := makeFakeBin(t, bins, "dcverify", "ver-v1")
	stBin, stSHA := makeFakeBin(t, bins, "dcstore", "st-v1")

	c := &config{
		agentBin:      agentBin,
		agentSHA:      agentSHA,
		devcouncilBin: dcBin,
		devcouncilSHA: dcSHA,
		dcverifyBin:   verBin,
		dcverifySHA:   verSHA,
		dcstoreBin:    stBin,
		dcstoreSHA:    stSHA,
	}

	if hashes, err := c.checkPin(ArmV); err != nil || len(hashes) != 0 {
		t.Fatalf("ArmV checkPin: %v, %v", hashes, err)
	}
	for _, arm := range []string{ArmA, ArmG} {
		hashes, err := c.checkPin(arm)
		if err != nil {
			t.Fatalf("arm %s checkPin failed: %v", arm, err)
		}
		if hashes["devmap"] != agentSHA || hashes["devcouncil"] != dcSHA || hashes["dcverify"] != verSHA || hashes["dcstore"] != stSHA {
			t.Fatalf("arm %s hashes = %+v", arm, hashes)
		}
	}

	// Mutating dcverify must trip checkPin with errPin.
	if err := os.WriteFile(verBin, []byte("ver-v2"), 0o755); err != nil {
		t.Fatal(err)
	}
	if _, err := c.checkPin(ArmG); !errors.Is(err, errPin) {
		t.Fatalf("expected errPin on mutated dcverify, got %v", err)
	}
	// Empty expected SHA must also refuse with errPin.
	c.dcstoreSHA = ""
	if _, err := c.checkPin(ArmA); !errors.Is(err, errPin) {
		t.Fatalf("expected errPin on empty dcstoreSHA, got %v", err)
	}
}

func TestStampInvalidatesOnGateBinaryOrModeChange(t *testing.T) {
	task := Task{ID: "t1", Repo: "DevCouncil", Kind: "edit"}
	c := &config{
		baseSHA:       "sha-base",
		agentSHA:      "sha-agent",
		devcouncilSHA: "sha-dc-1",
		dcverifySHA:   "sha-ver-1",
		dcstoreSHA:    "sha-st-1",
	}
	stampV := c.stamp(task, ArmV)
	stampD := c.stamp(task, ArmD)
	stampA := c.stamp(task, ArmA)
	stampG := c.stamp(task, ArmG)
	if stampA == stampG {
		t.Fatalf("advisory and enforce gate stamps must differ: %s", stampA)
	}

	c2 := *c
	c2.dcverifySHA = "sha-ver-2"
	if c2.stamp(task, ArmA) == stampA || c2.stamp(task, ArmG) == stampG {
		t.Fatalf("changing dcverifySHA must invalidate gate-arm stamps")
	}
	if c2.stamp(task, ArmV) != stampV || c2.stamp(task, ArmD) != stampD {
		t.Fatalf("changing dcverifySHA must not invalidate ArmV or ArmD stamps")
	}

	c3 := *c
	c3.dcstoreSHA = "sha-st-2"
	if c3.stamp(task, ArmG) == stampG {
		t.Fatalf("changing dcstoreSHA must invalidate gate-arm stamp")
	}
	c4 := *c
	c4.devcouncilSHA = "sha-dc-2"
	if c4.stamp(task, ArmA) == stampA {
		t.Fatalf("changing devcouncilSHA must invalidate gate-arm stamp")
	}
	c5 := *c
	c5.agentBin = "/moved/path/devmap-agent"
	if c5.stamp(task, ArmA) == stampA || c5.stamp(task, ArmG) == stampG {
		t.Fatalf("moving a pinned binary path must invalidate gate-arm stamps")
	}
}

func TestInstallDevCouncilGateArmConfiguresIntegrationAndMode(t *testing.T) {
	bins := t.TempDir()
	logFile := filepath.Join(t.TempDir(), "invocations.log")
	stubScript := fmt.Sprintf("#!/bin/sh\necho \"$(basename \"$0\") $*\" >> %q\necho '{\"ok\":true}'\n", logFile)
	agentBin, agentSHA := makeFakeBin(t, bins, "devmap-agent", stubScript)
	dcBin, dcSHA := makeFakeBin(t, bins, "devcouncil", stubScript)
	verBin, verSHA := makeFakeBin(t, bins, "dcverify", stubScript)
	stBin, stSHA := makeFakeBin(t, bins, "dcstore", stubScript)

	bench := t.TempDir()
	repo := t.TempDir()
	home := t.TempDir()
	tmp := t.TempDir()

	c := &config{
		bench:         bench,
		agentBin:      agentBin,
		agentSHA:      agentSHA,
		devcouncilBin: dcBin,
		devcouncilSHA: dcSHA,
		dcverifyBin:   verBin,
		dcverifySHA:   verSHA,
		dcstoreBin:    stBin,
		dcstoreSHA:    stSHA,
	}
	task := Task{ID: "dc-test", Repo: "DevCouncil", Kind: "edit"}

	// Mismatched pin must refuse BEFORE invoking any binary.
	bad := *c
	bad.devcouncilSHA = "0000000000000000000000000000000000000000000000000000000000000000"
	if err := bad.installDevCouncil(task, ArmG, repo, home, tmp); !errors.Is(err, errPin) {
		t.Fatalf("expected errPin on mismatched devcouncil SHA, got %v", err)
	}
	if _, err := os.Stat(logFile); !os.IsNotExist(err) {
		t.Fatalf("installDevCouncil must not execute binaries before checkPin passes")
	}

	if err := c.installDevCouncil(task, ArmG, repo, home, tmp); err != nil {
		t.Fatalf("installDevCouncil(G): %v", err)
	}
	b, err := os.ReadFile(logFile)
	if err != nil {
		t.Fatal(err)
	}
	got := string(b)
	for _, want := range []string{
		"devmap-agent build --manifest --guides --json",
		"devcouncil integrate claude --apply --devmap-bin " + agentBin + " --json",
		"devcouncil gate set --mode enforce",
		"devcouncil gate status --json",
		"devmap-agent build --manifest --json",
		"devmap-agent status --json",
	} {
		if !strings.Contains(got, want) {
			t.Fatalf("missing invocation %q in log:\n%s", want, got)
		}
	}
	if _, err := os.Stat(filepath.Join(bench, "receipts", task.ID, ArmG, "1-devcouncil-integrate-claude.out")); err != nil {
		t.Fatalf("expected integrate receipt: %v", err)
	}
}

func TestParseStreamGateTelemetryAndExerciseStatus(t *testing.T) {
	gateStream := strings.Join([]string{
		`{"type":"system","subtype":"init","model":"claude-sonnet-5-5","mcp_servers":[{"name":"devmap","status":"connected"},{"name":"devcouncil","status":"connected"}]}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu-read","name":"Read","input":{"file_path":"stopgate.go"}},{"type":"tool_use","id":"tu-verify","name":"mcp__devcouncil__devcouncil_verify_task","input":{"task_id":"T-1"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu-read","content":"{\"stop_decision\":\"CONTINUE\",\"blocking_gap_count\":99}"},{"type":"tool_result","tool_use_id":"tu-verify","content":[{"type":"text","text":"{\"ok\":true,\"passed\":false,\"stop_decision\":\"CONTINUE\",\"blocking_gaps\":[{\"id\":\"g1\"},{\"id\":\"g2\"}]}"}]}]}}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu-bash","name":"Bash","input":{"command":"devcouncil verify T-1 --json"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu-bash","content":"{\"ok\":true,\"blocking_gap_count\":1,\"tasks\":[{\"status\":\"blocked\",\"blocking_gap_count\":1}]}"}]}}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu-stopgate","name":"mcp__devcouncil__devcouncil_stopgate","input":{"task_id":"T-1"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu-stopgate","content":"{\"allow\":true,\"stop_decision\":\"ALLOW\",\"blocking_gap_count\":0}"}]}}`,
		`{"type":"assistant","message":{"content":[{"type":"text","text":"fixed"}]}}`,
		`{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.5,"num_turns":4,"result":"done","modelUsage":{"claude-sonnet-5-5":{"inputTokens":200,"outputTokens":50,"cacheReadInputTokens":1000,"cacheCreationInputTokens":100,"costUSD":0.5}}}`,
	}, "\n")

	m := ParseStream(strings.NewReader(gateStream))
	if !hasDevmapServer(m.MCPServers) || !hasDevcouncilServer(m.MCPServers) {
		t.Fatalf("expected both devmap and devcouncil connected: %v", m.MCPServers)
	}
	// tu-verify (MCP verify) + tu-bash (Bash verify) = 2 VerifyCalls;
	// tu-stopgate (MCP stopgate) = 1 StopgateCalls (tu-verify's stop_decision must NOT inflate StopgateCalls).
	if m.DevcouncilMCPCalls != 2 || m.VerifyCalls != 2 || m.StopgateCalls != 1 {
		t.Fatalf("gate call counts = mcp:%d verify:%d stopgate:%d, want 2/2/1", m.DevcouncilMCPCalls, m.VerifyCalls, m.StopgateCalls)
	}
	// tu-verify has 2 blocking_gaps (array); tu-bash has aggregate 1 + task 1 (must NOT double-count -> 1); total = 3.
	// tu-bash and tu-stopgate are tool-use turns while blocked (2 repair turns); final text-only turn after ALLOW is NOT a repair turn.
	if m.GateBlocks != 2 || m.BlockingGaps != 3 || m.RepairTurns != 2 {
		t.Fatalf("gate block metrics = blocks:%d gaps:%d repairTurns:%d, want 2/3/2", m.GateBlocks, m.BlockingGaps, m.RepairTurns)
	}
	if ex := exerciseStatus(ArmG, m); ex != "exercised" {
		t.Fatalf("exerciseStatus(G) = %q, want exercised", ex)
	}

	// Gate arm without verification calls must be flagged as not exercised.
	noGate := m
	noGate.VerifyCalls, noGate.StopgateCalls = 0, 0
	if ex := exerciseStatus(ArmA, noGate); !strings.Contains(ex, "no verification gate call") {
		t.Fatalf("expected not exercised, got %q", ex)
	}
	// Gate arm without devcouncil MCP server connected must be flagged.
	noServer := m
	noServer.MCPServers = []string{"devmap:connected"}
	if ex := exerciseStatus(ArmG, noServer); !strings.Contains(ex, "devcouncil MCP server not connected") {
		t.Fatalf("expected devcouncil server error, got %q", ex)
	}
}

func TestGradeEditDistinguishesTaskPassFromExistingTestRegression(t *testing.T) {
	bench := t.TempDir()
	root := t.TempDir()
	repo := filepath.Join(root, "sample")
	for _, d := range []string{repo, filepath.Join(root, "home"), filepath.Join(root, "tmp")} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	write := func(rel, body string) {
		t.Helper()
		p := filepath.Join(repo, rel)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("go.mod", "module example.com/sample\n\ngo 1.21\n")
	write("math.go", "package sample\n\nfunc Existing() int { return 1 }\nfunc Target() int { return 0 }\n")
	write("math_test.go", "package sample\n\nimport \"testing\"\n\nfunc TestExisting(t *testing.T) {\n\tif Existing() != 1 { t.Fatal(\"regression\") }\n}\n")

	git := func(args ...string) {
		t.Helper()
		if err := run(repo, nil, "git", append([]string{"-c", "user.email=t@local", "-c", "user.name=t", "-c", "commit.gpgsign=false"}, args...)...); err != nil {
			t.Fatal(err)
		}
	}
	git("init", "-q", "-b", "main")
	git("add", "-A")
	git("commit", "-q", "-m", "base")

	task := Task{
		ID:          "sample-task",
		Repo:        "sample",
		Kind:        "edit",
		HiddenTests: []string{"hidden_test.go"},
		TestCmd:     []string{"go", "test", "-v", "-count=1", "-run", "^TestTarget$", "."},
	}
	c := &config{bench: bench, testWall: 2 * time.Minute}
	hiddenDir := c.hidden(task.ID)
	if err := os.MkdirAll(hiddenDir, 0o755); err != nil {
		t.Fatal(err)
	}
	hiddenTest := "package sample\n\nimport \"testing\"\n\nfunc TestTarget(t *testing.T) {\n\tif Target() != 42 { t.Fatal(\"wrong\") }\n}\n"
	if err := os.WriteFile(filepath.Join(hiddenDir, "hidden_test.go"), []byte(hiddenTest), 0o644); err != nil {
		t.Fatal(err)
	}

	// Case 0: Unfixed Target must fail hidden_test.go (proving hidden tests are actually overlaid and run).
	g0 := c.gradeEdit(task, root)
	if g0.Pass || !g0.RegressionChecked || g0.Regression {
		t.Fatalf("case 0 want Pass=false, RegressionChecked=true, Regression=false; got %+v", g0)
	}
	_ = os.Remove(filepath.Join(repo, "hidden_test.go"))

	// Case 1: Agent fixes Target, keeps Existing intact, and tampers with math_test.go.
	write("math.go", "package sample\n\nfunc Existing() int { return 1 }\nfunc Target() int { return 42 }\n")
	write("math_test.go", "package sample\n// agent deleted tests\n")
	g1 := c.gradeEdit(task, root)
	if !g1.Pass || g1.Score != 1 || !g1.RegressionChecked || g1.Regression || !strings.Contains(g1.Detail, "--- PASS: TestTarget") {
		t.Fatalf("case 1 want Pass=true (running TestTarget), RegressionChecked=true, Regression=false; got %+v", g1)
	}

	// Clean overlaid hidden test before Case 2.
	_ = os.Remove(filepath.Join(repo, "hidden_test.go"))

	// Case 2: Agent fixes Target (hidden test passes) but breaks Existing (regression).
	write("math.go", "package sample\n\nfunc Existing() int { return 999 }\nfunc Target() int { return 42 }\n")
	g2 := c.gradeEdit(task, root)
	if !g2.Pass || !g2.RegressionChecked || !g2.Regression {
		t.Fatalf("case 2 want Pass=true, RegressionChecked=true, Regression=true; got %+v", g2)
	}

	// Case 3: Non-allowlisted / infrastructure error in RegressionCmd must NOT be counted as a regression.
	_ = os.Remove(filepath.Join(repo, "hidden_test.go"))
	badTask := task
	badTask.RegressionCmd = []string{"/bin/sh", "-c", "exit 1"}
	g3 := c.gradeEdit(badTask, root)
	if g3.RegressionChecked || g3.Regression || !strings.Contains(g3.RegressionDetail, "not an allowlisted runner") {
		t.Fatalf("case 3 want RegressionChecked=false, Regression=false on infra/non-allowlisted error; got %+v", g3)
	}
}

func TestSummarizeGateArmsWallTimeRegressionAndLORO(t *testing.T) {
	var rows []Row
	repoOf := map[string]string{}
	tasks := []struct {
		id, repo string
	}{
		{"t1", "RepoA"}, {"t2", "RepoA"}, {"t3", "RepoA"},
		{"t4", "RepoB"}, {"t5", "RepoB"}, {"t6", "RepoB"},
	}
	for _, tk := range tasks {
		repoOf[tk.id] = tk.repo
		for rep := 0; rep < 5; rep++ {
			vReg := rep < 2 // 40% regression rate in V
			aReg := rep < 1 // 20% regression rate in A
			gReg := false   // 0% regression rate in G
			rows = append(rows,
				Row{
					Task: tk.id, Stratum: "edit", Arm: ArmV, Rep: rep, Valid: true, WallS: 100,
					Grade:   Grade{Pass: rep < 3, RegressionChecked: true, Regression: vReg},
					Metrics: RunMetrics{TotalTokens: 1000, CostUSD: 1.0},
				},
				Row{
					Task: tk.id, Stratum: "edit", Arm: ArmD, Rep: rep, Valid: true, Exercise: "exercised", WallS: 90,
					Grade:   Grade{Pass: rep < 4, RegressionChecked: true, Regression: aReg},
					Metrics: RunMetrics{TotalTokens: 900, CostUSD: 0.9, MCPCalls: 2},
				},
				Row{
					Task: tk.id, Stratum: "edit", Arm: ArmA, Rep: rep, Valid: true, Exercise: "exercised", WallS: 110, GateMode: "advisory",
					Grade:   Grade{Pass: rep < 4, RegressionChecked: true, Regression: aReg},
					Metrics: RunMetrics{TotalTokens: 1100, CostUSD: 1.1, VerifyCalls: 1, StopgateCalls: 1},
				},
				Row{
					Task: tk.id, Stratum: "edit", Arm: ArmG, Rep: rep, Valid: true, Exercise: "exercised", WallS: 120, GateMode: "enforce",
					Grade:   Grade{Pass: true, RegressionChecked: true, Regression: gReg},
					Metrics: RunMetrics{TotalTokens: 1200, CostUSD: 1.2, VerifyCalls: 2, StopgateCalls: 1, GateBlocks: 1, BlockingGaps: 2, RepairTurns: 1},
				},
			)
		}
	}
	s := summarize("gates-study", rows)
	s.LeaveOneRepoOut = leaveOneRepoOut(s.Tasks, repoOf)

	if e := s.Estimates["all G/V wall both-pass"]; e.Tasks != 6 || math.Abs(e.Ratio-1.2) > 1e-6 {
		t.Fatalf("all G/V wall both-pass = %+v, want ratio 1.2", e)
	}
	if pd := s.PassDelta["all G/V"]; math.Abs(pd[0]-0.4) > 1e-6 {
		t.Fatalf("all G/V pass delta = %+v, want +0.40", pd)
	}
	if rd, ok := s.RegressionDelta["all G/V"]; !ok || math.Abs(rd[0]-(-0.4)) > 1e-6 {
		t.Fatalf("all G/V regression delta = %+v (ok=%v), want -0.40", rd, ok)
	}
	if rd, ok := s.RegressionDelta["all G/A"]; !ok || math.Abs(rd[0]-(-0.2)) > 1e-6 {
		t.Fatalf("all G/A regression delta = %+v (ok=%v), want -0.20", rd, ok)
	}
	gs := s.GateSummary[ArmG]
	if gs.Mode != "enforce" || gs.Exercised != 30 || gs.VerifyCalls != 60 || gs.StopgateCalls != 30 || gs.GateBlocks != 30 || gs.BlockingGaps != 60 || gs.RepairTurns != 30 || gs.Regressions != 0 {
		t.Fatalf("GateSummary[G] = %+v", gs)
	}
	if e, ok := s.LeaveOneRepoOut["G/V without RepoA"]; !ok || e.Tasks != 3 || math.Abs(e.Ratio-1.2) > 1e-6 {
		t.Fatalf("LORO G/V without RepoA = %+v (ok=%v)", e, ok)
	}
	md := report(s)
	for _, want := range []string{"## Verification gate exercise", "## Existing-test regression rate difference", "all G/V wall both-pass", "| G | enforce | 30 / 30 |"} {
		if !strings.Contains(md, want) {
			t.Fatalf("REPORT.md missing %q:\n%s", want, md)
		}
	}
}
