package main

import (
	"encoding/json/v2"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestErgonomicsHookDisabledRemainsBackwardCompatible(t *testing.T) {
	c := &config{bench: t.TempDir(), tag: "t1"}
	got, err := loadOrRunErgonomics(c)
	if err != nil {
		t.Fatalf("loadOrRunErgonomics disabled: %v", err)
	}
	if got != nil {
		t.Fatalf("expected nil when disabled, got %+v", got)
	}
	s := summarize("t1", []Row{row("a", ArmV, 0, true, 1000, 0.1)})
	b, err := json.Marshal(s)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(b), `"ergonomics"`) {
		t.Fatalf("summary JSON must omit ergonomics when nil: %s", string(b))
	}
}

func TestErgonomicsHookInvokesUnifiedCLIAndRendersMarkdown(t *testing.T) {
	tmp := t.TempDir()
	cliBin := filepath.Join(tmp, "ergonomics")
	build := exec.Command("go", "build", "-o", cliBin, ".")
	build.Dir = filepath.Join("..", "ergonomics")
	build.Env = append(os.Environ(), "GOWORK=off")
	if out, err := build.CombinedOutput(); err != nil {
		t.Fatalf("build ergonomics cli: %v\n%s", err, string(out))
	}

	c := &config{
		bench:         tmp,
		tag:           "study1",
		ergonomicsCLI: cliBin,
	}
	rawDir := filepath.Join(c.results(), "raw")
	if err := os.MkdirAll(rawDir, 0o755); err != nil {
		t.Fatal(err)
	}
	fixture := strings.Join([]string{
		`{"type":"system","subtype":"init","model":"claude-sonnet-5-5"}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"1","name":"mcp__devmap__devmap_impact","input":{"symbol":"Foo"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"1","is_error":false,"content":"caller.go:12"}]}}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"2","name":"Grep","input":{"pattern":"Foo"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"2","is_error":true,"content":"regex error"}]}}`,
		`{"type":"result","subtype":"success","is_error":false,"result":"done"}`,
	}, "\n")
	for _, name := range []string{"task1.0.F.jsonl", "task1.1.F.jsonl"} {
		if err := os.WriteFile(filepath.Join(rawDir, name), []byte(fixture), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	erg, err := loadOrRunErgonomics(c)
	if err != nil {
		t.Fatalf("loadOrRunErgonomics cli: %v", err)
	}
	if erg == nil || erg.SchemaVersion != "ergonomics.v1" || erg.Summary.NRuns != 2 {
		t.Fatalf("unexpected ergonomics report: %+v", erg)
	}
	if erg.Summary.CallsToFirstUseful.Mean != 2 || erg.Summary.WrongToolRate.Mean != 0.5 || erg.Summary.GrepFallbackRate.Mean != 0.5 {
		t.Fatalf("unexpected metrics: %+v", erg.Summary)
	}

	// Verify merging from the generated JSON file works identically.
	c2 := &config{bench: tmp, tag: "study1", ergonomicsJSON: filepath.Join(c.results(), "ergonomics.json")}
	erg2, err := loadOrRunErgonomics(c2)
	if err != nil {
		t.Fatalf("loadOrRunErgonomics json: %v", err)
	}
	if erg2.Summary.NRuns != 2 || erg2.Summary.ToolOutputTokens.Mean != erg.Summary.ToolOutputTokens.Mean {
		t.Fatalf("json merge mismatch: %+v vs %+v", erg2.Summary, erg.Summary)
	}

	s := summarize("study1", []Row{row("task1", ArmF, 0, true, 1000, 0.1)})
	s.Ergonomics = erg
	md := report(s)
	if !strings.Contains(md, "## Transcript ergonomics") || !strings.Contains(md, "grep_fallback_rate") {
		t.Fatalf("report markdown missing ergonomics section:\n%s", md)
	}
}

func TestErgonomicsHookPairedArmComparisonAndMarkdown(t *testing.T) {
	tmp := t.TempDir()
	cliBin := filepath.Join(tmp, "ergonomics")
	build := exec.Command("go", "build", "-o", cliBin, ".")
	build.Dir = filepath.Join("..", "ergonomics")
	build.Env = append(os.Environ(), "GOWORK=off")
	if out, err := build.CombinedOutput(); err != nil {
		t.Fatalf("build ergonomics cli: %v\n%s", err, string(out))
	}

	c := &config{
		bench:                  tmp,
		tag:                    "study-ab",
		ergonomicsCLI:          cliBin,
		ergonomicsBaselineArm:  ArmV,
		ergonomicsCandidateArm: ArmF,
	}
	rawDir := filepath.Join(c.results(), "raw")
	if err := os.MkdirAll(rawDir, 0o755); err != nil {
		t.Fatal(err)
	}

	vFixture := strings.Join([]string{
		`{"type":"system","subtype":"init","model":"claude-sonnet-5-5"}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"1","name":"Grep","input":{"pattern":"Foo"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"1","is_error":false,"content":"` + strings.Repeat("v", 160) + `"}]}}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"2","name":"Read","input":{"file_path":"a.go"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"2","is_error":true,"content":"missing"}]}}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"3","name":"Grep","input":{"pattern":"Bar"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"3","is_error":false,"content":"` + strings.Repeat("v", 120) + `"}]}}`,
		`{"type":"result","subtype":"success","is_error":false,"result":"done"}`,
	}, "\n")
	fFixture := strings.Join([]string{
		`{"type":"system","subtype":"init","model":"claude-sonnet-5-5"}`,
		`{"type":"assistant","message":{"content":[{"type":"tool_use","id":"1","name":"mcp__devmap__devmap_impact","input":{"symbol":"Foo"}}]}}`,
		`{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"1","is_error":false,"content":"caller.go:12"}]}}`,
		`{"type":"result","subtype":"success","is_error":false,"result":"done"}`,
	}, "\n")

	for _, rep := range []string{"0", "1", "2"} {
		if err := os.WriteFile(filepath.Join(rawDir, "task1."+rep+".V.jsonl"), []byte(vFixture), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(rawDir, "task1."+rep+".F.jsonl"), []byte(fFixture), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	erg, err := loadOrRunErgonomics(c)
	if err != nil {
		t.Fatalf("loadOrRunErgonomics paired: %v", err)
	}
	if erg == nil || erg.Comparison == nil {
		t.Fatalf("expected non-nil ergonomics comparison, got %+v", erg)
	}
	if !erg.Comparison.Paired || erg.Comparison.NPairs != 3 {
		t.Fatalf("expected paired n=3 comparison, got %+v", erg.Comparison)
	}
	if erg.Comparison.BaselineLabel != ArmV || erg.Comparison.CandidateLabel != ArmF {
		t.Fatalf("unexpected comparison labels: %+v", erg.Comparison)
	}

	md := renderErgonomicsMarkdown(erg)
	for _, want := range []string{
		"Comparison: F minus V (paired, n=3)",
		"delta mean",
		"delta median",
		"crosses zero",
		"verdict",
		"calls_to_first_useful_answer",
		"decrease",
	} {
		if !strings.Contains(strings.ToLower(md), strings.ToLower(want)) {
			t.Fatalf("ergonomics markdown missing %q:\n%s", want, md)
		}
	}

	// Incomplete arm pair must fail with an error.
	badCfg := &config{
		bench:                 tmp,
		tag:                   "study-ab",
		ergonomicsCLI:         cliBin,
		ergonomicsBaselineArm: ArmV,
	}
	if _, err := loadOrRunErgonomics(badCfg); err == nil {
		t.Fatalf("expected error when only -ergonomics-baseline-arm is set")
	}
}
