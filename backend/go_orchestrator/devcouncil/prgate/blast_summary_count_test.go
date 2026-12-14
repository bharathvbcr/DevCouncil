package prgate

import (
	"fmt"
	"strings"
	"testing"
)

// The blast summary and its omission note must count every affected test, not
// the list capped at MaxMarkdownRows, while the displayed rows stay capped.
func TestBlastSummaryCountsEveryAffectedTest(t *testing.T) {
	n := MaxMarkdownRows + 1
	b, paths := manyTestsBlast(n)
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: b, Attestation: attestationFor(paths, nil),
	})
	if rep.Summary.AffectedTests != n {
		t.Fatalf("summary affected tests = %d, want %d", rep.Summary.AffectedTests, n)
	}
	md := RenderMarkdown(rep)

	wantLine := fmt.Sprintf("**Affected tests:** %d\n", n)
	if !strings.Contains(md, wantLine) {
		t.Fatalf("blast summary line must say %q:\n%s", wantLine, md)
	}
	shown := strings.Count(md, "| `pkg/t")
	if shown != MaxBlastTests {
		t.Fatalf("displayed affected test rows = %d, want cap %d", shown, MaxBlastTests)
	}
	wantNote := fmt.Sprintf("_... and %d more test file(s) omitted._", n-MaxBlastTests)
	if !strings.Contains(md, wantNote) {
		t.Fatalf("omission note must say %q:\n%s", wantNote, md)
	}
}
