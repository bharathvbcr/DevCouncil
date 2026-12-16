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
