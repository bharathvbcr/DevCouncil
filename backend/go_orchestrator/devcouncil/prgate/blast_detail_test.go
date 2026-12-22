package prgate

import (
	"context"
	"fmt"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func evaluateBlastDetail(b *devmap.Blast, gaps ...verify.Gap) Report {
	rng := cleanRange()
	rng.Gaps = gaps
	return Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b,
	})
}

func TestBlastDetailListsTestsAndModulesByPathOnly(t *testing.T) {
	b := cleanBlast()
	b.Files = []devmap.BlastFile{
		{Path: "pkg/b/service.go", Symbols: 3, NearestDistance: 1},
		{Path: "pkg/a.go", Symbols: 2, Changed: true},
	}
	b.Modules = []devmap.BlastModule{
		{Path: ".", Files: 1, Symbols: 1, NearestDistance: 2, TestSignal: devmap.BlastTestSignalNone},
		{Path: "pkg/b", Files: 1, Symbols: 3, NearestDistance: 1, TestSignal: devmap.BlastTestSignalStale},
		{Path: "pkg/covered", Files: 1, Symbols: 2, Changed: true, TestSignal: devmap.BlastTestSignalChanged},
		{Path: "docs", Files: 1, Changed: true, TestSignal: devmap.BlastTestSignalNA},
		{Path: "pkg/murky", Files: 1, Symbols: 1, NearestDistance: 1, TestSignal: devmap.BlastTestSignalUnavailable},
	}
	b.Tests = []devmap.BlastTest{
		{Distance: 3, Path: "pkg/a_test.go"},
		{Distance: 2, Path: "pkg/b/service_test.go"},
		{Distance: 1, Path: "pkg/a_test.go"},
	}
	rep := evaluateBlastDetail(b)
	if rep.Outcome != OutcomeSuccess {
		t.Fatalf("outcome = %q: a test signal is advisory and must not change the verdict", rep.Outcome)
	}
	wantTests := []BlastTestItem{{Path: "pkg/a_test.go", Distance: 1}, {Path: "pkg/b/service_test.go", Distance: 2}}
	if !slices.Equal(rep.Blast.AffectedTestDetails, wantTests) || rep.Summary.AffectedTests != 2 {
		t.Errorf("tests = %+v (summary %d)", rep.Blast.AffectedTestDetails, rep.Summary.AffectedTests)
	}
	if rep.Blast.ImpactedModulesCount != 5 || rep.Blast.ImpactedModules[0].Path != "docs" || rep.Blast.ImpactedModules[4].Path != "." {
		t.Errorf("modules = %+v", rep.Blast.ImpactedModules)
	}
	if rep.Blast.ImpactedFilesCount != 2 || rep.Blast.ImpactedFiles[0].Path != "pkg/a.go" {
		t.Errorf("files = %+v", rep.Blast.ImpactedFiles)
	}

	out, err := RenderScrubbed(context.Background(), rep, nil)
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{
		"#### Affected Test Files", "| `pkg/a_test.go` | 1 |\n| `pkg/b/service_test.go` | 2 |",
		"#### Modules Without Updated Tests", "| `pkg/b` | `stale` | 1 |\n| `.` | `none` | 2 |",
		"_Test signal unavailable for 1 module(s)._",
	} {
		if !strings.Contains(out.Markdown, want) {
			t.Errorf("markdown lacks %q:\n%s", want, out.Markdown)
		}
	}
	for _, unwanted := range []string{"pkg/covered", "pkg/murky", "omitted"} {
		if strings.Contains(out.Markdown, unwanted) {
			t.Errorf("markdown holds %q:\n%s", unwanted, out.Markdown)
		}
	}
	for _, surface := range []string{out.Markdown, string(out.JSON), string(out.SARIF)} {
		if strings.Contains(surface, "DO_NOT_LEAK") {
			t.Errorf("a symbol name leaked:\n%s", surface)
		}
	}

	// The accessor must hand out copies.
	first := out.Report.Report()
	first.Blast.AffectedTestDetails[0].Path = "x"
	first.Blast.ImpactedModules[0].Path = "x"
	first.Blast.ImpactedFiles[0].Path = "x"
	first.Blast.ModuleTestSignals[devmap.BlastTestSignalNone] = 99
	again := out.Report.Report().Blast
	if again.AffectedTestDetails[0].Path == "x" || again.ImpactedModules[0].Path == "x" ||
		again.ImpactedFiles[0].Path == "x" || again.ModuleTestSignals[devmap.BlastTestSignalNone] != 1 {
		t.Errorf("Report() shares memory with the scrubbed report: %+v", again)
	}
}

func TestBlastDetailIsAbsentWhenTheProducerSendsNone(t *testing.T) {
	b := cleanBlast()
	b.Tests = nil
	rep := evaluateBlastDetail(b)
	js, err := RenderJSON(rep)
	if err != nil {
		t.Fatal(err)
	}
	for _, key := range []string{"affected_test_details", "impacted_modules", "impacted_files", "module_test_signals"} {
		if strings.Contains(string(js), key) {
			t.Errorf("JSON holds %q", key)
		}
	}
	if md := RenderMarkdown(rep); strings.Contains(md, "#### Affected Test Files") || strings.Contains(md, "#### Modules Without") {
		t.Errorf("empty section rendered:\n%s", md)
	}
}

func TestBlastDetailWithholdsSecretPaths(t *testing.T) {
	b := cleanBlast()
	b.Tests = []devmap.BlastTest{{Distance: 1, Path: ".env.production"}, {Distance: 2, Path: "certs/prod.pem"}}
	b.Files = []devmap.BlastFile{{Path: ".env.production", Symbols: 1, Changed: true}}
	b.Modules = []devmap.BlastModule{{Path: "deploy/secrets", Files: 1, Symbols: 1, TestSignal: devmap.BlastTestSignalNone}}
	rep := evaluateBlastDetail(b)
	// Two withheld files are still two affected tests.
	if rep.Summary.AffectedTests != 2 || len(rep.Blast.AffectedTestDetails) != 2 {
		t.Errorf("affected tests = %d, details = %+v", rep.Summary.AffectedTests, rep.Blast.AffectedTestDetails)
	}
	out, err := RenderScrubbed(context.Background(), rep, nil)
	if err != nil {
		t.Fatal(err)
	}
	for _, secret := range []string{".env.production", "prod.pem", "deploy/secrets"} {
		if strings.Contains(out.Markdown, secret) || strings.Contains(string(out.JSON), secret) {
			t.Errorf("%q leaked:\n%s\n%s", secret, out.Markdown, out.JSON)
		}
	}
}

func TestBlastDetailRefusesInvalidPaths(t *testing.T) {
	for name, edit := range map[string]func(*devmap.Blast){
		"file":   func(b *devmap.Blast) { b.Files = []devmap.BlastFile{{Path: "../x.go"}} },
		"module": func(b *devmap.Blast) { b.Modules = []devmap.BlastModule{{Path: "/etc"}} },
	} {
		b := cleanBlast()
		edit(b)
		if q := QualifyBlast(b, nil, testHead); !q.Error || q.ErrorCode != BlastErrInvalidPath {
			t.Errorf("%s: %+v", name, q)
		}
	}
}

func TestBlastDetailIsCappedAndNeverDisplacesAFinding(t *testing.T) {
	const n = 150
	// Long enough that the capped tables alone would overrun the comment.
	long := strings.Repeat("d", 4000)
	b := cleanBlast()
	b.Tests = nil
	for i := range n {
		b.Tests = append(b.Tests, devmap.BlastTest{Distance: i % 3, Path: fmt.Sprintf("t%03d_test.go", i)})
		b.Files = append(b.Files, devmap.BlastFile{Path: fmt.Sprintf("m%03d/a.go", i), Symbols: 1, NearestDistance: i % 3})
		b.Modules = append(b.Modules, devmap.BlastModule{Path: fmt.Sprintf("m%03d", i), Files: 1, Symbols: 1, NearestDistance: i % 3, TestSignal: devmap.BlastTestSignalStale})
	}
	rep := evaluateBlastDetail(b)
	if len(rep.Blast.AffectedTestDetails) != MaxBlastDetailItems || len(rep.Blast.ImpactedModules) != MaxBlastDetailItems || len(rep.Blast.ImpactedFiles) != MaxBlastDetailItems {
		t.Errorf("uncapped: tests=%d modules=%d files=%d", len(rep.Blast.AffectedTestDetails), len(rep.Blast.ImpactedModules), len(rep.Blast.ImpactedFiles))
	}
	if len(rep.Blast.AffectedTests) != n || rep.Blast.ImpactedModulesCount != n || rep.Blast.ImpactedFilesCount != n {
		t.Errorf("a total was capped: %d %d %d", len(rep.Blast.AffectedTests), rep.Blast.ImpactedModulesCount, rep.Blast.ImpactedFilesCount)
	}
	md := RenderMarkdown(rep)
	for _, want := range []string{
		fmt.Sprintf("and %d more test file(s) omitted", n-MaxBlastDetailRows),
		fmt.Sprintf("and %d more module(s) omitted", n-MaxBlastDetailRows),
	} {
		if !strings.Contains(md, want) {
			t.Errorf("markdown lacks %q", want)
		}
	}
	slices.Reverse(b.Tests)
	slices.Reverse(b.Files)
	slices.Reverse(b.Modules)
	if RenderMarkdown(evaluateBlastDetail(b)) != md {
		t.Error("markdown depends on the producer's order")
	}

	for i := range b.Tests {
		b.Tests[i].Path = long + "/" + b.Tests[i].Path
	}
	file := "pkg/a.go"
	md = RenderMarkdown(evaluateBlastDetail(b, verify.Gap{ID: "G1", Severity: "high", GapType: "stub", File: &file, Blocking: true}))
	if len(md) > MaxCommentBytes || !strings.Contains(md, "Report truncated") {
		t.Errorf("comment is %d bytes and must be cut to %d", len(md), MaxCommentBytes)
	}
	if !strings.Contains(md, "#### Findings") || !strings.Contains(md, "`pkg/a.go`") {
		t.Error("blast detail pushed a finding out of the comment")
	}
}
