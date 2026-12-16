package main

import (
	"bytes"
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestCrossFormatGoldenParity(t *testing.T) {
	claudeFile, err := os.Open(filepath.Join("testdata", "parity", "claude_equiv.jsonl"))
	if err != nil {
		t.Fatalf("open claude fixture: %v", err)
	}
	defer claudeFile.Close()

	manviFile, err := os.Open(filepath.Join("testdata", "parity", "manvi_equiv.ndjson"))
	if err != nil {
		t.Fatalf("open manvi fixture: %v", err)
	}
	defer manviFile.Close()

	ct := ParseAuto(claudeFile)
	mt := ParseAuto(manviFile)

	if ct.SourceFormat != FormatClaude {
		t.Fatalf("claude auto-detect = %q, want %q", ct.SourceFormat, FormatClaude)
	}
	if mt.SourceFormat != FormatManvi {
		t.Fatalf("manvi auto-detect = %q, want %q", mt.SourceFormat, FormatManvi)
	}

	cm := ComputeRunMetrics(ct)
	mm := ComputeRunMetrics(mt)

	// Verify exact values for all 4 canonical metrics on both adapters.
	// Output byte lengths: 41 (11 tok) + 20 (5 tok) + 80 (20 tok) + 60 (15 tok) = 201 bytes, 51 tokens.
	wantBytes := 41 + 20 + 80 + 60
	wantTokens := EstimateTokens("caller_a.go:10 caller_b.go:20 caller_c.go") +
		EstimateTokens("file not found: miss") +
		EstimateTokens("pkg/text/truncate.go:42: func truncateRunes(s string, n int) string { return s }") +
		EstimateTokens("func truncateRunes(s string, n int) string {\n\treturn s[:n]\n}")

	for name, got := range map[string]RunErgonomics{"claude": cm, "manvi": mm} {
		if got.CallsToFirstUseful != 4 {
			t.Errorf("%s: calls_to_first_useful_answer = %d, want 4", name, got.CallsToFirstUseful)
		}
		if math.Abs(got.WrongToolRate-0.25) > 1e-9 {
			t.Errorf("%s: wrong_tool_rate = %v, want 0.25", name, got.WrongToolRate)
		}
		if math.Abs(got.GrepFallbackRate-0.25) > 1e-9 {
			t.Errorf("%s: grep_fallback_rate = %v, want 0.25", name, got.GrepFallbackRate)
		}
		if got.ToolOutputBytes != wantBytes || got.ToolOutputTokens != wantTokens {
			t.Errorf("%s: output bytes/tokens = %d/%d, want %d/%d", name, got.ToolOutputBytes, got.ToolOutputTokens, wantBytes, wantTokens)
		}
		if !got.HasUsefulAnswer || got.BadLines != 0 {
			t.Errorf("%s: has_useful_answer=%v bad_lines=%d", name, got.HasUsefulAnswer, got.BadLines)
		}
	}

	// Prove 100% cross-format parity on all metric fields.
	if cm.CallsToFirstUseful != mm.CallsToFirstUseful ||
		cm.WrongToolRate != mm.WrongToolRate ||
		cm.GrepFallbackRate != mm.GrepFallbackRate ||
		cm.ToolOutputTokens != mm.ToolOutputTokens ||
		cm.ToolOutputBytes != mm.ToolOutputBytes ||
		cm.TotalToolCalls != mm.TotalToolCalls ||
		cm.WrongToolCalls != mm.WrongToolCalls ||
		cm.GrepFallbackCalls != mm.GrepFallbackCalls {
		t.Fatalf("cross-format parity mismatch:\nclaude=%+v\nmanvi=%+v", cm, mm)
	}
}

func TestBadLinesIncrementedOnSchemaMismatches(t *testing.T) {
	claudeBad := strings.Join([]string{
		`not json at all`,
		`[1,2,3]`,
		`{"no_type_field":true}`,
		`{"type":"unknown_event"}`,
		`{"type":"assistant"}`,
		`{"type":"user"}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","name":""}]}}`,
		`{"type":"result","subtype":"success","result":"ok"}`,
	}, "\n")
	ct := ParseClaudeStream(strings.NewReader(claudeBad))
	if ct.BadLines != 7 {
		t.Fatalf("claude bad_lines = %d, want 7", ct.BadLines)
	}

	manviBad := strings.Join([]string{
		`not json`,
		`42`,
		`{"no_kind_field":true}`,
		`{"kind":"bogus.kind"}`,
		`{"kind":"tool.start","tool":""}`,
		`{"kind":"tool.start","tool":"devcouncil_read_file","agent":"child-1"}`,
		`{"kind":"assistant.text","text":"ok"}`,
	}, "\n")
	mt := ParseManviStream(strings.NewReader(manviBad))
	if mt.BadLines != 5 {
		t.Fatalf("manvi bad_lines = %d, want 5 (child event must not be counted as bad)", mt.BadLines)
	}
}

func TestCallsToFirstUsefulStopsAtFirstNonErrorResult(t *testing.T) {
	stream := strings.Join([]string{
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"1","name":"Read","input":{"file_path":"a.go"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"1","is_error":false,"content":"abcd"}]}}`,
		`{"type":"result","subtype":"success","is_error":false,"result":"First useful answer"}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"2","name":"Bash","input":{"command":"echo late"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"2","is_error":false,"content":"late"}]}}`,
		`{"type":"result","subtype":"success","is_error":false,"result":"Second wake-up answer"}`,
	}, "\n")
	m := ComputeRunMetrics(ParseClaudeStream(strings.NewReader(stream)))
	if m.CallsToFirstUseful != 1 || m.TotalToolCalls != 2 {
		t.Fatalf("got calls_to_first=%d total=%d, want 1 and 2", m.CallsToFirstUseful, m.TotalToolCalls)
	}
}

func TestShellGrepAndDevmapClassification(t *testing.T) {
	stream := strings.Join([]string{
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"1","name":"Bash","input":{"command":"devmap impact Foo"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"1","is_error":false,"content":"out1"}]}}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"2","name":"Bash","input":{"command":"rg -n Foo backend/"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"2","is_error":false,"content":"out2"}]}}`,
		`{"type":"result","subtype":"success","is_error":false,"result":"done"}`,
	}, "\n")
	m := ComputeRunMetrics(ParseClaudeStream(strings.NewReader(stream)))
	if m.GrepCalls != 1 || m.GrepFallbackCalls != 1 || math.Abs(m.GrepFallbackRate-0.5) > 1e-9 {
		t.Fatalf("shell devmap->rg fallback = %+v, want 1/2", m)
	}
}

func TestManviRefusalCountedAsWrongTool(t *testing.T) {
	stream := strings.Join([]string{
		`{"kind":"tool.start","tool":"devcouncil_read_file","arguments":{"path":"a.go"}}`,
		`{"kind":"tool.result","tool":"devcouncil_read_file","is_error":false,"text":"[harness: refused, not run: 4 steps in a row]"}`,
		`{"kind":"tool.start","tool":"devcouncil_grep","arguments":{"pattern":"x"}}`,
		`{"kind":"tool.result","tool":"devcouncil_grep","is_error":false,"text":"match"}`,
		`{"kind":"assistant.text","text":"answer"}`,
	}, "\n")
	m := ComputeRunMetrics(ParseManviStream(strings.NewReader(stream)))
	if m.WrongToolCalls != 1 || math.Abs(m.WrongToolRate-0.5) > 1e-9 {
		t.Fatalf("refusal wrong_tool = %+v, want 1/2", m)
	}
	if m.GrepFallbackCalls != 1 || math.Abs(m.GrepFallbackRate-0.5) > 1e-9 {
		t.Fatalf("post-refusal grep fallback = %+v, want 1/2", m)
	}
}

func TestBootstrapAggregationAndPairedDeltaChecks(t *testing.T) {
	baseline := []RunErgonomics{
		{TaskID: "t1", Rep: 0, CallsToFirstUseful: 6, WrongToolRate: 0.20, GrepFallbackRate: 0.30, ToolOutputTokens: 1000},
		{TaskID: "t1", Rep: 1, CallsToFirstUseful: 8, WrongToolRate: 0.25, GrepFallbackRate: 0.40, ToolOutputTokens: 1200},
		{TaskID: "t2", Rep: 0, CallsToFirstUseful: 5, WrongToolRate: 0.15, GrepFallbackRate: 0.20, ToolOutputTokens: 900},
		{TaskID: "t2", Rep: 1, CallsToFirstUseful: 7, WrongToolRate: 0.20, GrepFallbackRate: 0.30, ToolOutputTokens: 1100},
	}
	// Candidate reduces calls & output tokens consistently (CI excludes 0),
	// while wrong_tool_rate oscillates around 0 (CI crosses 0).
	candidate := []RunErgonomics{
		{TaskID: "t1", Rep: 0, CallsToFirstUseful: 3, WrongToolRate: 0.25, GrepFallbackRate: 0.10, ToolOutputTokens: 500},
		{TaskID: "t1", Rep: 1, CallsToFirstUseful: 4, WrongToolRate: 0.15, GrepFallbackRate: 0.10, ToolOutputTokens: 600},
		{TaskID: "t2", Rep: 0, CallsToFirstUseful: 2, WrongToolRate: 0.20, GrepFallbackRate: 0.05, ToolOutputTokens: 450},
		{TaskID: "t2", Rep: 1, CallsToFirstUseful: 3, WrongToolRate: 0.15, GrepFallbackRate: 0.10, ToolOutputTokens: 550},
	}

	cfg := defaultBootstrapConfig()
	agg := AggregateRuns(baseline, cfg)
	if agg.NRuns != 4 || math.Abs(agg.CallsToFirstUseful.Mean-6.5) > 1e-9 || math.Abs(agg.CallsToFirstUseful.Median-6.5) > 1e-9 {
		t.Fatalf("aggregate calls = %+v", agg.CallsToFirstUseful)
	}
	if !(agg.CallsToFirstUseful.CI95[0] <= agg.CallsToFirstUseful.Mean && agg.CallsToFirstUseful.Mean <= agg.CallsToFirstUseful.CI95[1]) {
		t.Fatalf("mean outside CI: %+v", agg.CallsToFirstUseful)
	}

	cmp := CompareRuns("baseline", "candidate", baseline, candidate, cfg)
	if !cmp.Paired || cmp.NPairs != 4 {
		t.Fatalf("comparison pairing = %+v", cmp)
	}
	if cmp.CallsToFirstUseful.CrossesZero || !cmp.CallsToFirstUseful.ExcludesZero || cmp.CallsToFirstUseful.Direction != "decrease" {
		t.Fatalf("calls delta should exclude zero as decrease: %+v", cmp.CallsToFirstUseful)
	}
	if cmp.CallsToFirstUseful.Negative != 4 || cmp.CallsToFirstUseful.Positive != 0 {
		t.Fatalf("calls sign counts = %+v", cmp.CallsToFirstUseful)
	}
	if !cmp.WrongToolRate.CrossesZero || cmp.WrongToolRate.ExcludesZero || cmp.WrongToolRate.Direction != "inconclusive" {
		t.Fatalf("wrong_tool delta should cross zero as inconclusive: %+v", cmp.WrongToolRate)
	}
	if cmp.ToolOutputTokens.CrossesZero || cmp.ToolOutputTokens.Direction != "decrease" {
		t.Fatalf("tool_output_tokens delta should exclude zero as decrease: %+v", cmp.ToolOutputTokens)
	}
}

func TestCLIEndToEndArchivedDirectoriesAndMarkdown(t *testing.T) {
	tmp := t.TempDir()
	baseDir := filepath.Join(tmp, "baseline")
	candDir := filepath.Join(tmp, "candidate")
	if err := os.MkdirAll(baseDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(candDir, 0o755); err != nil {
		t.Fatal(err)
	}

	// Write 3 repeated Claude baseline transcripts and 3 paired Manvi candidate transcripts
	// (even cross-format baseline vs candidate works seamlessly!).
	claudeLines := func(extraBytes int) string {
		pad := strings.Repeat("x", extraBytes)
		return strings.Join([]string{
			`{"type":"system","subtype":"init","model":"claude-sonnet-5-5"}`,
			`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"1","name":"mcp__devmap__devmap_search","input":{"query":"q"}}]}}`,
			`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"1","is_error":false,"content":"` + pad + `"}]}}`,
			`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"2","name":"Grep","input":{"pattern":"q"}}]}}`,
			`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"2","is_error":false,"content":"` + pad + `"}]}}`,
			`{"type":"result","subtype":"success","is_error":false,"result":"answer"}`,
		}, "\n")
	}
	manviLines := func(extraBytes int) string {
		pad := strings.Repeat("y", extraBytes)
		return strings.Join([]string{
			`{"kind":"session.start","model":"claude-haiku-5-5"}`,
			`{"kind":"tool.start","tool":"devcouncil_batch","arguments":{"calls":[{}]}}`,
			`{"kind":"tool.result","tool":"devcouncil_batch","is_error":false,"text":"` + pad + `"}`,
			`{"kind":"assistant.text","text":"answer"}`,
			`{"kind":"turn.usage","input_tokens":100,"output_tokens":10}`,
		}, "\n")
	}

	for rep := 0; rep < 3; rep++ {
		nameBase := filepath.Join(baseDir, "taskA."+string(rune('0'+rep))+".V.jsonl")
		nameCand := filepath.Join(candDir, "taskA-r"+string(rune('0'+rep))+"-C.ndjson")
		if err := os.WriteFile(nameBase, []byte(claudeLines(80+rep*20)), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(nameCand, []byte(manviLines(40+rep*8)), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	jsonOut := filepath.Join(tmp, "out", "report.json")
	mdOut := filepath.Join(tmp, "out", "report.md")
	var stdout, stderr bytes.Buffer
	err := runCLI([]string{
		"analyze",
		"--baseline", baseDir,
		"--candidate", candDir,
		"--json-out", jsonOut,
		"--markdown-out", mdOut,
	}, &stdout, &stderr)
	if err != nil {
		t.Fatalf("runCLI: %v (stderr=%s)", err, stderr.String())
	}

	rawJSON, err := os.ReadFile(jsonOut)
	if err != nil {
		t.Fatalf("read jsonOut: %v", err)
	}
	var rep Report
	if err := json.Unmarshal(rawJSON, &rep); err != nil {
		t.Fatalf("unmarshal report: %v", err)
	}
	if rep.SchemaVersion != SchemaVersion || rep.Summary.NRuns != 6 {
		t.Fatalf("unexpected report header: schema=%q n_runs=%d", rep.SchemaVersion, rep.Summary.NRuns)
	}
	if rep.Comparison == nil || !rep.Comparison.Paired || rep.Comparison.NPairs != 3 {
		t.Fatalf("expected paired n=3 comparison, got %+v", rep.Comparison)
	}
	if rep.Comparison.CallsToFirstUseful.CrossesZero || rep.Comparison.CallsToFirstUseful.Direction != "decrease" {
		t.Fatalf("expected calls decrease, got %+v", rep.Comparison.CallsToFirstUseful)
	}
	if rep.Comparison.ToolOutputTokens.CrossesZero || rep.Comparison.ToolOutputTokens.Direction != "decrease" {
		t.Fatalf("expected tool output tokens decrease, got %+v", rep.Comparison.ToolOutputTokens)
	}

	rawMD, err := os.ReadFile(mdOut)
	if err != nil {
		t.Fatalf("read mdOut: %v", err)
	}
	md := string(rawMD)
	for _, want := range []string{"# Transcript Ergonomics Report", "calls_to_first_useful_answer", "wrong_tool_rate", "grep_fallback_rate", "tool_output_tokens", "Comparison: candidate minus baseline"} {
		if !strings.Contains(md, want) {
			t.Errorf("markdown missing %q:\n%s", want, md)
		}
	}
}

func TestManviBenchArmInferenceAndPairedAnalysis(t *testing.T) {
	taskID, rep, arm := ParseTranscriptFilename("off/transcripts/binsearch.rep0.ndjson")
	if taskID != "binsearch" || rep != 0 || arm != "off" {
		t.Fatalf("ParseTranscriptFilename nested = (%q, %d, %q), want (binsearch, 0, off)", taskID, rep, arm)
	}
	taskID, rep, arm = ParseTranscriptFilename("/tmp/study/on/transcripts/ttlcache.rep2.ndjson")
	if taskID != "ttlcache" || rep != 2 || arm != "on" {
		t.Fatalf("ParseTranscriptFilename abs nested = (%q, %d, %q), want (ttlcache, 2, on)", taskID, rep, arm)
	}
	// Flat files preserve empty-arm fallback.
	for _, flat := range []string{"binsearch.rep0.ndjson", "transcripts/binsearch.rep0.ndjson", "/tmp/raw/binsearch.rep1.ndjson"} {
		_, _, gotArm := ParseTranscriptFilename(flat)
		if gotArm != "" {
			t.Fatalf("ParseTranscriptFilename(%q) arm = %q, want empty", flat, gotArm)
		}
	}

	tmp := t.TempDir()
	offDir := filepath.Join(tmp, "off", "transcripts")
	onDir := filepath.Join(tmp, "on", "transcripts")
	if err := os.MkdirAll(offDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(onDir, 0o755); err != nil {
		t.Fatal(err)
	}

	makeManvi := func(calls int, padBytes int) string {
		lines := []string{`{"kind":"session.start","model":"replay-ci-model"}`}
		pad := strings.Repeat("a", padBytes)
		for i := 0; i < calls; i++ {
			lines = append(lines,
				`{"kind":"tool.start","tool":"devcouncil_grep","arguments":{"pattern":"x"}}`,
				`{"kind":"tool.result","tool":"devcouncil_grep","is_error":false,"text":"`+pad+`"}`,
			)
		}
		lines = append(lines, `{"kind":"assistant.text","text":"done"}`)
		return strings.Join(lines, "\n") + "\n"
	}

	for repIdx := 0; repIdx < 3; repIdx++ {
		offPath := filepath.Join(offDir, "binsearch.rep"+string(rune('0'+repIdx))+".ndjson")
		onPath := filepath.Join(onDir, "binsearch.rep"+string(rune('0'+repIdx))+".ndjson")
		if err := os.WriteFile(offPath, []byte(makeManvi(4, 120+repIdx*16)), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(onPath, []byte(makeManvi(2, 40+repIdx*8)), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	cfg := BootstrapConfig{Samples: 1000, Alpha: 0.05, Seed: 20261215}
	repObj, err := AnalyzePath(tmp, FormatManvi, "off", "on", cfg)
	if err != nil {
		t.Fatalf("AnalyzePath: %v", err)
	}
	if repObj.Comparison == nil {
		t.Fatalf("expected non-nil Comparison")
	}
	if !repObj.Comparison.Paired || repObj.Comparison.NPairs != 3 {
		t.Fatalf("expected paired n=3, got paired=%v n_pairs=%d", repObj.Comparison.Paired, repObj.Comparison.NPairs)
	}
	if repObj.Comparison.BaselineLabel != "off" || repObj.Comparison.CandidateLabel != "on" {
		t.Fatalf("unexpected labels: %q vs %q", repObj.Comparison.BaselineLabel, repObj.Comparison.CandidateLabel)
	}
	if repObj.Comparison.CallsToFirstUseful.CrossesZero || repObj.Comparison.CallsToFirstUseful.Direction != "decrease" {
		t.Fatalf("expected calls decrease, got %+v", repObj.Comparison.CallsToFirstUseful)
	}

	// Verify repeated-run determinism with identical seed produces byte-identical JSON.
	out1 := filepath.Join(tmp, "det1.json")
	out2 := filepath.Join(tmp, "det2.json")
	var stdout, stderr bytes.Buffer
	argsBase := []string{"analyze", "--input", tmp, "--format", "manvi", "--baseline-arm", "off", "--candidate-arm", "on", "--seed", "20261215"}
	if err := runCLI(append(append([]string{}, argsBase...), "--json-out", out1), &stdout, &stderr); err != nil {
		t.Fatalf("runCLI 1: %v", err)
	}
	if err := runCLI(append(append([]string{}, argsBase...), "--json-out", out2), &stdout, &stderr); err != nil {
		t.Fatalf("runCLI 2: %v", err)
	}
	b1, err := os.ReadFile(out1)
	if err != nil {
		t.Fatal(err)
	}
	b2, err := os.ReadFile(out2)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(b1, b2) {
		t.Fatalf("repeated runs with same seed were not byte-identical")
	}
}

func TestCommittedBaselineReportAndManifest(t *testing.T) {
	manifestBytes, err := os.ReadFile(filepath.Join("baselines", "manifest.json"))
	if err != nil {
		t.Fatalf("read baselines/manifest.json: %v", err)
	}
	var manifest struct {
		SchemaVersion string   `json:"schema_version"`
		ReportFile    string   `json:"report_file"`
		CommitSHA     string   `json:"commit_sha"`
		ModelID       string   `json:"model_id"`
		Tasks         []string `json:"tasks"`
		RepeatCount   int      `json:"repeat_count"`
		NRuns         int      `json:"n_runs"`
	}
	if err := json.Unmarshal(manifestBytes, &manifest); err != nil {
		t.Fatalf("unmarshal manifest: %v", err)
	}
	if manifest.SchemaVersion != SchemaVersion || manifest.CommitSHA == "" || manifest.ModelID == "" || len(manifest.Tasks) == 0 || manifest.RepeatCount < 3 {
		t.Fatalf("incomplete manifest metadata: %+v", manifest)
	}

	reportBytes, err := os.ReadFile(filepath.Join("baselines", manifest.ReportFile))
	if err != nil {
		t.Fatalf("read baseline report %s: %v", manifest.ReportFile, err)
	}
	if strings.Contains(string(reportBytes), "/Users/") || strings.Contains(string(reportBytes), "/home/") || strings.Contains(string(reportBytes), "/tmp/") {
		t.Fatalf("baseline report must not contain personal or temp paths")
	}
	var rep Report
	if err := json.Unmarshal(reportBytes, &rep); err != nil {
		t.Fatalf("unmarshal baseline report: %v", err)
	}
	if rep.SchemaVersion != SchemaVersion {
		t.Fatalf("baseline schema_version = %q, want %q", rep.SchemaVersion, SchemaVersion)
	}
	if rep.Summary.NRuns == 0 || rep.Summary.NRuns != manifest.NRuns {
		t.Fatalf("baseline summary.n_runs = %d, want %d", rep.Summary.NRuns, manifest.NRuns)
	}
	for _, m := range []MetricSummary{
		rep.Summary.CallsToFirstUseful,
		rep.Summary.WrongToolRate,
		rep.Summary.GrepFallbackRate,
		rep.Summary.ToolOutputTokens,
	} {
		if m.N != rep.Summary.NRuns || math.IsNaN(m.Mean) || math.IsInf(m.Mean, 0) || math.IsNaN(m.CI95[0]) || math.IsNaN(m.CI95[1]) {
			t.Fatalf("invalid metric summary in baseline: %+v", m)
		}
	}
	seenTasks := map[string]bool{}
	for _, r := range rep.Runs {
		seenTasks[r.TaskID] = true
	}
	for _, taskID := range manifest.Tasks {
		if !seenTasks[taskID] {
			t.Fatalf("baseline missing expected real task ID %q", taskID)
		}
	}
}
