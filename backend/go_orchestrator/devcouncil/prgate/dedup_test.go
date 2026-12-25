package prgate

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// One removed function is reported by breaking-check, diff-check and the file
// preview. It is one finding, and no engine's symbol name reaches the report.
func TestEvaluateCountsOneBrokenSymbolOnce(t *testing.T) {
	in := baseCleanRangeInput()
	in.Mode = "enforce"
	line := 7
	in.Breaking = &devmap.BreakingCheckReport{
		Schema: devmap.BreakingCheckSchemaVersion, BaseSHA: in.BaseSHA, HeadSHA: in.HeadSHA,
		Verdict: "blocking", BlockingCount: 1,
		Findings: []devmap.BreakingFinding{{
			ID: "b1", Kind: "symbol_removed", Severity: "blocking", Blocking: true,
			FilePath: "pkg/api.go", Line: line, SymbolName: "SecretInternalFn",
		}},
	}
	in.DiffCheck = &devmap.DiffCheck{
		HeadSHA: in.HeadSHA, Complete: true,
		Findings: []devmap.DiffCheckFinding{{
			Kind: "breaking_symbol_removed", Path: "pkg/api.go", Line: &line,
			QualifiedName: "pkg/api.go::SecretInternalFn",
		}},
	}
	in.Previews = []PreviewCheckResult{{Path: "pkg/api.go", Report: &devmap.PreviewReport{
		FilePath: "pkg/api.go", DeltaAvailable: true,
		Symbols: []devmap.PreviewSymbol{{
			SymbolName: "SecretInternalFn", QualifiedName: "pkg/api.go::SecretInternalFn",
			Change: devmap.PreviewChangeRemoved,
		}},
	}}}

	rep := Evaluate(in)
	if len(rep.Findings) != 1 || rep.Summary.BlockingFindings != 1 || rep.Summary.AdvisoryFindings != 0 {
		t.Fatalf("findings = %+v, summary = %+v; want one blocking finding", rep.Findings, rep.Summary)
	}
	f := rep.Findings[0]
	if f.ID != "b1" || f.Severity != "blocking" || f.Line != line || !f.Blocking {
		t.Fatalf("merged finding = %+v", f)
	}
	raw, err := RenderJSON(rep)
	if err != nil {
		t.Fatal(err)
	}
	if out := string(raw) + RenderMarkdown(rep); strings.Contains(out, "SecretInternalFn") {
		t.Fatalf("a symbol name leaked:\n%s", out)
	}
}

func TestDeduplicateBreakingKeepsDistinctSymbolsApart(t *testing.T) {
	item := func(gap, path, symbol string, line int) FindingItem {
		f := FindingItem{GapType: gap, Path: path, Line: line, Severity: "high"}
		f.identify(path, symbol)
		return f
	}
	const removed = "breaking_symbol_removed"
	for _, tc := range []struct {
		name string
		in   []FindingItem
		want int
	}{
		{"different symbols", []FindingItem{item(removed, "a.go", "F", 0), item(removed, "a.go", "G", 0)}, 2},
		{"different files", []FindingItem{item(removed, "a.go", "F", 0), item(removed, "b.go", "F", 0)}, 2},
		{"different gaps", []FindingItem{item(removed, "a.go", "F", 0), item("breaking_signature_changed", "a.go", "F", 0)}, 2},
		{"two lines", []FindingItem{item(removed, "a.go", "F", 3), item(removed, "a.go", "F", 9)}, 2},
		{"two owners", []FindingItem{item(removed, "a.py", "a.py::A.run", 0), item(removed, "a.py", "a.py::B.run", 0)}, 2},
		{"a bare name with two owners", []FindingItem{
			item(removed, "a.py", "run", 0), item(removed, "a.py", "A.run", 0), item(removed, "a.py", "B.run", 0),
		}, 3},
		{"a bare name with one owner", []FindingItem{item(removed, "a.py", "run", 4), item(removed, "a.py", "A.run", 0)}, 1},
		{"no symbol", []FindingItem{item(removed, "a.go", "", 0), item(removed, "a.go", "", 0)}, 2},
		{"a route with and without a file", []FindingItem{
			item("breaking_route_mismatch", "api.ts", "GET /users", 2), item("api_shape_mismatch", "", "GET /users", 0),
		}, 1},
		{"two routes without files", []FindingItem{
			item("api_shape_mismatch", "", "GET /a.json", 0), item("api_shape_mismatch", "", "GET /b.json", 0),
		}, 2},
		{"one route declared in two files", []FindingItem{
			item("api_shape_mismatch", "", "GET /health", 0), item("api_shape_mismatch", "", "GET /health", 0),
		}, 2},
		{"one route declared in two files, one of them named", []FindingItem{
			item("breaking_route_mismatch", "a.py", "GET /health", 0),
			item("api_shape_mismatch", "", "GET /health", 0), item("api_shape_mismatch", "", "GET /health", 0),
		}, 2},
	} {
		if got := deduplicateBreaking(tc.in); len(got) != tc.want {
			t.Errorf("%s: %d findings, want %d: %+v", tc.name, len(got), tc.want, got)
		}
	}
}
