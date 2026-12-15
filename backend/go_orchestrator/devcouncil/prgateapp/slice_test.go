package prgateapp

import (
	"context"
	"encoding/json"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestCLIRunnerRunReviewSliceRequiresConfiguredDevMapBin(t *testing.T) {
	runner := &CLIRunner{}
	_, err := runner.RunReviewSlice(context.Background(), RunRequest{
		CloneURL: "https://example.com/org/repo.git",
		BaseSHA:  strings.Repeat("a", 40),
		HeadSHA:  strings.Repeat("b", 40),
	}, devmap.SlicePROptions{Budget: 8000})
	if err == nil || !strings.Contains(err.Error(), "devmap binary path is not configured") {
		t.Fatalf("expected missing devmap binary error, got %v", err)
	}
}

func TestPublicPRGateReportRemainsSourceFreeFromInternalReviewSlice(t *testing.T) {
	secretBody := "func secretBillingFormula() int { return 424242 }"
	secretSymbol := "billing/engine.go::secretBillingFormula"

	// Internal review slice carries source code and symbol names for metered workers.
	sliceArtifact := InternalReviewSlice{
		Owner:      "acme",
		Repo:       "payments",
		PullNumber: 12,
		BaseSHA:    strings.Repeat("a", 40),
		HeadSHA:    strings.Repeat("b", 40),
		Slice: &devmap.SlicePRResult{
			Change:     strings.Repeat("a", 40) + ".." + strings.Repeat("b", 40),
			HeadSHA:    strings.Repeat("b", 40),
			Budget:     8000,
			Resolution: "indexed",
			Shown:      1,
			Total:      1,
			Hidden:     0,
			TokensUsed: 32,
			Complete:   true,
			Symbols: []devmap.SliceSymbol{
				{
					QualifiedName: secretSymbol,
					FilePath:      "billing/engine.go",
					StartLine:     1,
					EndLine:       1,
					ChangedLines:  1,
					Body:          secretBody,
					Tokens:        32,
				},
			},
		},
	}

	// Public PR Gate report uses only deterministic blast counts/paths.
	report := prgate.Evaluate(prgate.EvalInput{
		Mode:    "enforce",
		BaseSHA: sliceArtifact.BaseSHA,
		HeadSHA: sliceArtifact.HeadSHA,
		Blast: &devmap.Blast{
			Change:   sliceArtifact.Slice.Change,
			Complete: true,
			ChangedFiles: []devmap.BlastChangedFile{
				{Path: "billing/engine.go", Status: "modified"},
			},
			Seeds: []devmap.BlastSeed{
				{FilePath: "billing/engine.go", QualifiedName: secretSymbol, StartLine: 1, EndLine: 1},
			},
			Tests: []devmap.BlastTest{
				{Distance: 1, Path: "billing/engine_test.go"},
			},
		},
	})

	md := prgate.RenderMarkdown(report)
	sarifBytes, err := prgate.RenderSARIF(report)
	if err != nil {
		t.Fatalf("RenderSARIF failed: %v", err)
	}
	sarif := string(sarifBytes)

	for _, leaked := range []string{secretBody, secretSymbol, "secretBillingFormula"} {
		if strings.Contains(md, leaked) {
			t.Errorf("public PR Gate Markdown leaked %q", leaked)
		}
		if strings.Contains(sarif, leaked) {
			t.Errorf("public PR Gate SARIF leaked %q", leaked)
		}
	}

	rawSliceJSON, err := json.Marshal(sliceArtifact)
	if err != nil {
		t.Fatalf("json.Marshal(InternalReviewSlice) failed: %v", err)
	}
	for _, leaked := range []string{secretBody, secretSymbol, "secretBillingFormula"} {
		if strings.Contains(string(rawSliceJSON), leaked) {
			t.Errorf("json.Marshal(InternalReviewSlice) leaked %q: %s", leaked, string(rawSliceJSON))
		}
	}
}
