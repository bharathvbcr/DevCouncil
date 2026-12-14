package prgate

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// dedupBreakFixture builds the three breaks pr-gate can see through both the
// #277 range diff-check and the #278 per-file preview + shape-check pass: a
// removed symbol with callers, a changed signature with callers, and an API
// route whose handler no longer returns a field its consumer reads.
func dedupBreakFixture(headSHA string) (*devmap.DiffCheck, []PreviewCheckResult, *devmap.ShapeCheckReport) {
	line2 := 2
	line5 := 5
	dc := &devmap.DiffCheck{
		Change:       "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.." + headSHA,
		BaseSHA:      "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		HeadSHA:      headSHA,
		Complete:     true,
		FilesTotal:   1,
		FilesChecked: 1,
		Findings: []devmap.DiffCheckFinding{
			{
				Kind:          "breaking_symbol_removed",
				Path:          "src/api.go",
				Line:          &line2,
				Symbol:        "RemovedFn",
				QualifiedName: "src/api.go::RemovedFn",
				BrokenCallers: []devmap.DiffCheckCaller{{TargetSymbol: "src/api.go::RemovedFn", CallerFile: "src/client.go", CallerSymbol: "src/client.go::Main", Confidence: 0.9}},
			},
			{
				Kind:          "breaking_signature_changed",
				Path:          "src/api.go",
				Line:          &line5,
				Symbol:        "Run",
				QualifiedName: "src/api.go::Run",
				BrokenCallers: []devmap.DiffCheckCaller{{TargetSymbol: "src/api.go::Run", CallerFile: "src/client.go", CallerSymbol: "src/client.go::Main", Confidence: 0.9}},
			},
			{
				Kind:             "api_shape_mismatch",
				Path:             "src/api.go",
				Route:            "/api/items",
				Verb:             "GET",
				MissingInHandler: []string{"price"},
			},
		},
		Degraded: []devmap.DiffCheckDegraded{},
	}
	previews := []PreviewCheckResult{{
		Path: "src/api.go",
		Report: &devmap.PreviewReport{
			FilePath:        "src/api.go",
			ParseStatus:     "Clean",
			DeltaAvailable:  true,
			FileIsIndexed:   true,
			ComparedAgainst: "disk",
			Symbols: []devmap.PreviewSymbol{
				{SymbolName: "RemovedFn", QualifiedName: "src/api.go::RemovedFn", Kind: "function", Change: devmap.PreviewChangeRemoved},
				{SymbolName: "Run", QualifiedName: "src/api.go::Run", Kind: "function", Change: devmap.PreviewChangeSignatureChanged},
			},
			BrokenCallers: devmap.PreviewCallersPage{
				Items: []devmap.PreviewCaller{{TargetSymbol: "src/api.go::Run", CallerFile: "src/client.go", CallerSymbol: "src/client.go::Main", Confidence: 0.9}},
				Shown: 1,
				Total: 1,
			},
		},
	}}
	mismatch := devmap.ShapeCheckItem{Route: "/api/items", Verb: "GET", RouteID: "GET /api/items", MissingInHandler: []string{"price"}, Mismatch: true, Verdict: "mismatch", ConsumerCount: 1}
	shape := &devmap.ShapeCheckReport{
		Checks:        []devmap.ShapeCheckItem{mismatch},
		MismatchCount: 1,
		Mismatches:    []devmap.ShapeCheckItem{mismatch},
		Scan:          devmap.RouteScanStatus{Complete: true},
	}
	return dc, previews, shape
}

func countGapTypes(findings []FindingItem) map[string]int {
	got := map[string]int{}
	for _, f := range findings {
		got[f.GapType]++
	}
	return got
}

// The same three breaks fed through the range diff-check and through the
// preview + shape-check pass must each be reported once, not twice.
func TestEvaluateBreakSeenByBothProducersIsReportedOnce(t *testing.T) {
	headSHA := "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
	rng, blast := baseCleanRangeAndBlast(headSHA)
	dc, previews, shape := dedupBreakFixture(headSHA)

	rep := Evaluate(EvalInput{
		Mode:       "enforce",
		BaseSHA:    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		HeadSHA:    headSHA,
		Range:      rng,
		Blast:      blast,
		DiffCheck:  dc,
		Previews:   previews,
		ShapeCheck: shape,
	})
	if rep.Outcome != OutcomeFailure || rep.ExitCode != ExitFail {
		t.Fatalf("expected failure/1, got %s/%d", rep.Outcome, rep.ExitCode)
	}
	if rep.Summary.BlockingFindings != 3 {
		t.Fatalf("blocking_findings=%d want 3 (one per break): %+v", rep.Summary.BlockingFindings, rep.Findings)
	}
	got := countGapTypes(rep.Findings)
	for _, want := range []string{"breaking_symbol_removed", "breaking_signature_changed", "api_shape_mismatch"} {
		if got[want] != 1 {
			t.Fatalf("gap_type %q reported %d times, want 1: %+v", want, got[want], rep.Findings)
		}
	}
	// The diff-check copy is the one kept: it carries the line number.
	for _, f := range rep.Findings {
		if f.GapType == "breaking_symbol_removed" && f.Line != 2 {
			t.Fatalf("expected the diff-check finding (line 2) to be kept, got %+v", f)
		}
	}
	// Both producers still ran and are recorded as run.
	for _, gate := range []string{"devmap_diff_check", "devmap_preview", "devmap_shape_check"} {
		found := false
		for _, g := range rep.GatesRun {
			if g == gate {
				found = true
			}
		}
		if !found {
			t.Fatalf("gates_run %v missing %q", rep.GatesRun, gate)
		}
	}
}

// A break that only one producer sees is still reported: the dedup drops a
// finding only when the other producer reported the same identity.
func TestEvaluateBreakSeenByOneProducerIsStillReported(t *testing.T) {
	headSHA := "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
	rng, blast := baseCleanRangeAndBlast(headSHA)
	base := "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

	// 1. Only the preview + shape-check pass sees the breaks; the diff-check is
	//    clean. All three are reported.
	_, previews, shape := dedupBreakFixture(headSHA)
	cleanDC := &devmap.DiffCheck{
		Change: base + ".." + headSHA, BaseSHA: base, HeadSHA: headSHA, Complete: true,
		FilesTotal: 1, FilesChecked: 1, Findings: []devmap.DiffCheckFinding{}, Degraded: []devmap.DiffCheckDegraded{},
	}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: base, HeadSHA: headSHA, Range: rng, Blast: blast,
		DiffCheck: cleanDC, Previews: previews, ShapeCheck: shape,
	})
	if rep.ExitCode != ExitFail || rep.Summary.BlockingFindings != 3 {
		t.Fatalf("preview-only breaks: exit=%d blocking=%d want 1/3: %+v", rep.ExitCode, rep.Summary.BlockingFindings, rep.Findings)
	}

	// 2. Only the diff-check sees the breaks; preview and shape-check are
	//    clean. All three are reported.
	dc, _, _ := dedupBreakFixture(headSHA)
	cleanPreview := []PreviewCheckResult{{
		Path: "src/api.go",
		Report: &devmap.PreviewReport{
			FilePath: "src/api.go", ParseStatus: "Clean", DeltaAvailable: true, FileIsIndexed: true, ComparedAgainst: "disk",
			Symbols:       []devmap.PreviewSymbol{{SymbolName: "Run", QualifiedName: "src/api.go::Run", Kind: "function", Change: "BodyChanged"}},
			BrokenCallers: devmap.PreviewCallersPage{Items: []devmap.PreviewCaller{}},
		},
	}}
	cleanShape := &devmap.ShapeCheckReport{Checks: []devmap.ShapeCheckItem{}, Mismatches: []devmap.ShapeCheckItem{}, Scan: devmap.RouteScanStatus{Complete: true}}
	rep = Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: base, HeadSHA: headSHA, Range: rng, Blast: blast,
		DiffCheck: dc, Previews: cleanPreview, ShapeCheck: cleanShape,
	})
	if rep.ExitCode != ExitFail || rep.Summary.BlockingFindings != 3 {
		t.Fatalf("diff-check-only breaks: exit=%d blocking=%d want 1/3: %+v", rep.ExitCode, rep.Summary.BlockingFindings, rep.Findings)
	}

	// 3. Both producers report a break, but different ones: the diff-check
	//    sees RemovedFn, the preview sees a different removed symbol and the
	//    shape-check a different route. Nothing matches, so all are reported.
	line2 := 2
	onlyRemoved := &devmap.DiffCheck{
		Change: base + ".." + headSHA, BaseSHA: base, HeadSHA: headSHA, Complete: true, FilesTotal: 1, FilesChecked: 1,
		Findings: []devmap.DiffCheckFinding{{
			Kind: "breaking_symbol_removed", Path: "src/api.go", Line: &line2, Symbol: "RemovedFn", QualifiedName: "src/api.go::RemovedFn",
		}},
		Degraded: []devmap.DiffCheckDegraded{},
	}
	otherPreview := []PreviewCheckResult{{
		Path: "src/api.go",
		Report: &devmap.PreviewReport{
			FilePath: "src/api.go", ParseStatus: "Clean", DeltaAvailable: true, FileIsIndexed: true, ComparedAgainst: "disk",
			Symbols:       []devmap.PreviewSymbol{{SymbolName: "OtherFn", QualifiedName: "src/api.go::OtherFn", Kind: "function", Change: devmap.PreviewChangeRemoved}},
			BrokenCallers: devmap.PreviewCallersPage{Items: []devmap.PreviewCaller{}},
		},
	}}
	otherRoute := devmap.ShapeCheckItem{Route: "/api/orders", Verb: "POST", RouteID: "POST /api/orders", MissingInHandler: []string{"total"}, Mismatch: true}
	otherShape := &devmap.ShapeCheckReport{Checks: []devmap.ShapeCheckItem{otherRoute}, Mismatches: []devmap.ShapeCheckItem{otherRoute}, MismatchCount: 1, Scan: devmap.RouteScanStatus{Complete: true}}
	rep = Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: base, HeadSHA: headSHA, Range: rng, Blast: blast,
		DiffCheck: onlyRemoved, Previews: otherPreview, ShapeCheck: otherShape,
	})
	got := countGapTypes(rep.Findings)
	if rep.Summary.BlockingFindings != 3 || got["breaking_symbol_removed"] != 2 || got["api_shape_mismatch"] != 1 {
		t.Fatalf("distinct breaks: blocking=%d gap types=%v want 3 (2 removed, 1 shape): %+v", rep.Summary.BlockingFindings, got, rep.Findings)
	}

	// 4. When the diff-check could not run, nothing is dropped from the
	//    preview + shape-check pass (and the diff-check error still outranks
	//    the findings in the verdict, as #277 pins).
	rep = Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: base, HeadSHA: headSHA, Range: rng, Blast: blast,
		DiffCheck: dc, DiffCheckErr: errDiffCheckForTest{}, Previews: previews, ShapeCheck: shape,
	})
	if rep.Summary.BlockingFindings != 3 || rep.ExitCode != ExitError || rep.ErrorCode != DiffCheckErrUnavailable {
		t.Fatalf("diff-check error: blocking=%d exit=%d code=%q want 3/2/%s", rep.Summary.BlockingFindings, rep.ExitCode, rep.ErrorCode, DiffCheckErrUnavailable)
	}
}

type errDiffCheckForTest struct{}

func (errDiffCheckForTest) Error() string { return "diff-check unavailable" }
