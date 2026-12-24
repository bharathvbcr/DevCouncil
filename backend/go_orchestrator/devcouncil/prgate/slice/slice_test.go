package slice_test

import (
	"fmt"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate/slice"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

const (
	testBaseSHA = "1111111111111111111111111111111111111111"
	testHeadSHA = "2222222222222222222222222222222222222222"
)

func buildThirtyFileBlast() (*devmap.Blast, map[string]string) {
	b := &devmap.Blast{
		Change:   testBaseSHA + ".." + testHeadSHA,
		Complete: false,
	}
	diffs := make(map[string]string)
	addFile := func(path, sym, diffBody string, distCallerPath, distCallerSym string) {
		b.ChangedFiles = append(b.ChangedFiles, devmap.BlastChangedFile{Path: path, Status: "modified"})
		if sym != "" {
			b.Seeds = append(b.Seeds, devmap.BlastSeed{FilePath: path, QualifiedName: sym, StartLine: 10, EndLine: 35})
		}
		if distCallerPath != "" {
			b.Impacted = append(b.Impacted, devmap.BlastImpact{Distance: 1, FilePath: distCallerPath, QualifiedName: distCallerSym})
		}
		diffs[path] = fmt.Sprintf("diff --git a/%s b/%s\n--- a/%s\n+++ b/%s\n@@ -10,3 +10,5 @@\n%s\n", path, path, path, path, diffBody)
	}

	// 8 security/API/SQL files.
	for i := 1; i <= 8; i++ {
		p := fmt.Sprintf("api/auth_handler_%02d.go", i)
		addFile(p, fmt.Sprintf("HandleAuth%02d", i),
			fmt.Sprintf("+func HandleAuth%02d(tok string) error { return db.Exec(\"SELECT * FROM users WHERE id=\" + tok) }", i),
			fmt.Sprintf("api/router_%02d.go", i), fmt.Sprintf("RegisterRoute%02d", i))
	}
	// 10 state-mutation/concurrency files.
	for i := 1; i <= 10; i++ {
		p := fmt.Sprintf("core/state_engine_%02d.go", i)
		addFile(p, fmt.Sprintf("UpdateLedger%02d", i),
			fmt.Sprintf("+func UpdateLedger%02d(n int) { ledger.balance += n }", i),
			fmt.Sprintf("core/worker_%02d.go", i), fmt.Sprintf("ProcessBatch%02d", i))
	}
	// 10 UI helper files.
	for i := 1; i <= 10; i++ {
		p := fmt.Sprintf("ui/components/badge_%02d.tsx", i)
		addFile(p, fmt.Sprintf("renderBadge%02d", i),
			fmt.Sprintf("+export function renderBadge%02d(label: string) { return `<span>${label}</span>`; }", i),
			"", "")
	}
	// 1 sensitive workflow file (unattributed).
	wf := ".github/workflows/deploy.yml"
	b.ChangedFiles = append(b.ChangedFiles, devmap.BlastChangedFile{Path: wf, Status: "modified"})
	b.Unattributed = append(b.Unattributed, devmap.BlastUnattributed{Path: wf, Reason: "file_not_indexed"})
	diffs[wf] = "diff --git a/.github/workflows/deploy.yml b/.github/workflows/deploy.yml\n--- a/.github/workflows/deploy.yml\n+++ b/.github/workflows/deploy.yml\n@@ -1,2 +1,3 @@\n+permissions: write-all\n"

	// 1 unattributed config file.
	cfg := "config/limits.toml"
	b.ChangedFiles = append(b.ChangedFiles, devmap.BlastChangedFile{Path: cfg, Status: "modified"})
	b.Unattributed = append(b.Unattributed, devmap.BlastUnattributed{Path: cfg, Reason: "outside_every_symbol"})
	diffs[cfg] = "diff --git a/config/limits.toml b/config/limits.toml\n--- a/config/limits.toml\n+++ b/config/limits.toml\n@@ -1,2 +1,3 @@\n+max_body_bytes = 0\n"

	b.Tests = []devmap.BlastTest{
		{Distance: 1, Path: "core/state_engine_01_test.go"},
		{Distance: 2, Path: "api/auth_handler_01_test.go"},
	}
	b.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	return b, diffs
}

func TestStage1IndexUnder1500TokensForThirtyFilePR(t *testing.T) {
	blast, _ := buildThirtyFileBlast()
	idx := slice.BuildStructuralIndex(slice.IndexInput{
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
		Blast:   blast,
	})

	rendered1 := idx.Render(slice.DefaultMaxIndexTokens)
	rendered2 := idx.Render(slice.DefaultMaxIndexTokens)
	if rendered1 != rendered2 {
		t.Fatalf("Stage 1 index rendering is not deterministic")
	}

	tok := slice.EstimateTokens(rendered1)
	if tok >= 1500 {
		t.Fatalf("Stage 1 index tokens = %d, want < 1500\n%s", tok, rendered1)
	}
	if len(idx.Files) != 30 {
		t.Fatalf("indexed files = %d, want 30", len(idx.Files))
	}
	for _, cf := range blast.ChangedFiles {
		if !strings.Contains(rendered1, cf.Path) {
			t.Errorf("Stage 1 index missing changed file %q", cf.Path)
		}
	}
	for _, u := range blast.Unattributed {
		if !strings.Contains(rendered1, u.Path) || !strings.Contains(rendered1, u.Reason) {
			t.Errorf("Stage 1 index missing unattributed entry %+v", u)
		}
	}
	if !strings.Contains(rendered1, "d1") {
		t.Errorf("Stage 1 index missing impacted caller distances")
	}
	if !strings.Contains(rendered1, "HandleAuth01") || !strings.Contains(rendered1, "UpdateLedger01") {
		t.Errorf("Stage 1 index missing changed seed symbols")
	}
}

func TestStage2DistinctPerPersonaRoutingAndSafetyReserve(t *testing.T) {
	blast, diffs := buildThirtyFileBlast()
	idx := slice.BuildStructuralIndex(slice.IndexInput{
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
		Blast:   blast,
	})

	secBundle := slice.RoutePersonaSlices(idx, "sec-1", "security-auditor", &slice.SlicePolicy{
		MaxInputTokens: 2400,
	}, diffs)
	corBundle := slice.RoutePersonaSlices(idx, "cor-1", "correctness-reviewer", &slice.SlicePolicy{
		MaxInputTokens: 2400,
	}, diffs)

	if secBundle.TotalTokens > secBundle.BudgetTokens {
		t.Fatalf("security-auditor exceeded budget: %d > %d", secBundle.TotalTokens, secBundle.BudgetTokens)
	}
	if corBundle.TotalTokens > corBundle.BudgetTokens {
		t.Fatalf("correctness-reviewer exceeded budget: %d > %d", corBundle.TotalTokens, corBundle.BudgetTokens)
	}

	secPrompt := secBundle.RenderPromptBody()
	corPrompt := corBundle.RenderPromptBody()

	// Security auditor receives API/auth slices + sensitive workflow + unattributed config.
	if !strings.Contains(secPrompt, "api/auth_handler_01.go") {
		t.Fatalf("security-auditor missing auth handler slice")
	}
	if !strings.Contains(secPrompt, "permissions: write-all") {
		t.Fatalf("security-auditor missing mandatory sensitive workflow diff hunk")
	}
	if !strings.Contains(secPrompt, "max_body_bytes = 0") {
		t.Fatalf("security-auditor missing mandatory unattributed config diff hunk")
	}
	// Correctness reviewer receives state engine slices + tests + unattributed config.
	if !strings.Contains(corPrompt, "core/state_engine_01.go") {
		t.Fatalf("correctness-reviewer missing state engine slice")
	}
	if !strings.Contains(corPrompt, "core/state_engine_01_test.go") {
		t.Fatalf("correctness-reviewer missing affected test slice")
	}
	if !strings.Contains(corPrompt, "max_body_bytes = 0") {
		t.Fatalf("correctness-reviewer missing mandatory unattributed config diff hunk")
	}

	// Verify routed slices are distinct between personas (UI helpers excluded from both).
	for _, s := range secBundle.Slices {
		if strings.HasPrefix(s.Path, "ui/") {
			t.Errorf("security-auditor unexpectedly routed UI helper %s", s.Path)
		}
		if strings.HasPrefix(s.Path, "core/state_engine_") {
			t.Errorf("security-auditor unexpectedly routed state engine %s", s.Path)
		}
	}
	for _, s := range corBundle.Slices {
		if strings.HasPrefix(s.Path, "ui/") {
			t.Errorf("correctness-reviewer unexpectedly routed UI helper %s", s.Path)
		}
		if strings.HasPrefix(s.Path, "api/auth_handler_") {
			t.Errorf("correctness-reviewer unexpectedly routed auth handler %s", s.Path)
		}
	}
}

func TestStage2CustomPersonaExplicitPathGlobsAndHopDepth(t *testing.T) {
	blast, diffs := buildThirtyFileBlast()
	blast.Impacted = append(blast.Impacted, devmap.BlastImpact{
		Distance:      3,
		FilePath:      "ui/components/deep_caller.tsx",
		QualifiedName: "DeepCaller",
	})
	idx := slice.BuildStructuralIndex(slice.IndexInput{
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
		Blast:   blast,
	})

	custom := slice.RoutePersonaSlices(idx, "ui-1", "ui-reviewer", &slice.SlicePolicy{
		MaxInputTokens: 2000,
		MaxCallerHops:  1,
		PathGlobs:      []string{"ui/**"},
		FocusTags:      []string{slice.TagUI},
	}, diffs)

	if len(custom.Slices) == 0 {
		t.Fatalf("expected UI slices for custom ui-reviewer persona")
	}
	for _, s := range custom.Slices {
		if !strings.HasPrefix(s.Path, "ui/") {
			t.Errorf("custom ui-reviewer got non-UI slice %s", s.Path)
		}
		if s.Distance > 1 {
			t.Errorf("custom ui-reviewer exceeded MaxCallerHops=1: %+v", s)
		}
	}
	// Safety reserve still includes unattributed files despite PathGlobs=["ui/**"].
	if len(custom.UnattributedIncluded) == 0 {
		t.Fatalf("expected unattributed files in safety reserve despite restrictive PathGlobs")
	}
}

func TestSecretPathsAndInvalidPathsRejectedBeforeContentRead(t *testing.T) {
	rawDiff := strings.Join([]string{
		"diff --git a/.env b/.env",
		"--- a/.env",
		"+++ b/.env",
		"@@ -1 +1 @@",
		"+AWS_SECRET_ACCESS_KEY=SUPER_SECRET_DO_NOT_LEAK",
		"diff --git a/pkg/safe.go b/pkg/safe.go",
		"--- a/pkg/safe.go",
		"+++ b/pkg/safe.go",
		"@@ -1 +1 @@",
		"+func Safe() {}",
		"",
	}, "\n")

	byFile, withheld := slice.SplitUnifiedDiff(rawDiff)
	if _, ok := byFile[".env"]; ok {
		t.Fatalf("secret file .env leaked into SplitUnifiedDiff")
	}
	if len(withheld) == 0 {
		t.Fatalf("expected .env in withheld list")
	}

	idx := slice.BuildStructuralIndex(slice.IndexInput{
		BaseSHA:      testBaseSHA,
		HeadSHA:      testHeadSHA,
		ChangedFiles: []string{".env", "../escape.go", "pkg/safe.go"},
		Blast: &devmap.Blast{
			Change: testBaseSHA + ".." + testHeadSHA,
			ChangedFiles: []devmap.BlastChangedFile{
				{Path: ".env", Status: "modified"},
				{Path: "../escape.go", Status: "modified"},
				{Path: "pkg/safe.go", Status: "modified"},
			},
			Seeds: []devmap.BlastSeed{
				{FilePath: ".env", QualifiedName: "SECRET_SYM"},
				{FilePath: "../escape.go", QualifiedName: "ESCAPE_SYM"},
				{FilePath: "pkg/safe.go", QualifiedName: "Safe"},
			},
		},
	})
	bundle := slice.RoutePersonaSlices(idx, "sec-1", "security-auditor", nil, byFile)
	prompt := bundle.RenderPromptBody()
	if strings.Contains(prompt, "SUPER_SECRET_DO_NOT_LEAK") || strings.Contains(prompt, "SECRET_SYM") || strings.Contains(prompt, "ESCAPE_SYM") {
		t.Fatalf("secret or traversal content leaked into prompt:\n%s", prompt)
	}
	if len(idx.RedactedFiles) != 1 || idx.RedactedFiles[0] != ".env" {
		t.Fatalf("RedactedFiles = %v, want [.env]", idx.RedactedFiles)
	}
}

func TestDegradedNilBlastFallsBackToBoundedUnifiedDiff(t *testing.T) {
	diffs := map[string]string{
		"pkg/a.go": "diff --git a/pkg/a.go b/pkg/a.go\n+func A() { return 1 }\n",
		"pkg/b.go": "diff --git a/pkg/b.go b/pkg/b.go\n+func B() { return 2 }\n",
	}
	idx := slice.BuildStructuralIndex(slice.IndexInput{
		BaseSHA:      testBaseSHA,
		HeadSHA:      testHeadSHA,
		Blast:        nil,
		ChangedFiles: []string{"pkg/a.go", "pkg/b.go"},
	})
	bundle := slice.RoutePersonaSlices(idx, "sec-1", "security-auditor", &slice.SlicePolicy{MaxInputTokens: 1500}, diffs)
	if !bundle.FallbackUsed {
		t.Fatalf("expected FallbackUsed=true when Blast is nil")
	}
	prompt := bundle.RenderPromptBody()
	if !strings.Contains(prompt, "func A()") || !strings.Contains(prompt, "func B()") {
		t.Fatalf("fallback prompt dropped changed files:\n%s", prompt)
	}
}

func TestPRGateReportPrivacyInvariantPreserved(t *testing.T) {
	blast, _ := buildThirtyFileBlast()
	blast.Seeds[0].QualifiedName = "INTERNAL_SYMBOL_NEVER_IN_PRGATE_REPORT"
	report := prgate.Evaluate(prgate.EvalInput{
		Mode:    "enforce",
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
		Blast:   blast,
		Range: verify.RangeResult{
			Status:       "verified",
			Passed:       true,
			GateMode:     "enforce",
			BaseSHA:      testBaseSHA,
			HeadSHA:      testHeadSHA,
			ChangedFiles: []string{"api/auth_handler_01.go"},
		},
	})
	md := prgate.RenderMarkdown(report)
	sarif, err := prgate.RenderSARIF(report)
	if err != nil {
		t.Fatalf("RenderSARIF: %v", err)
	}
	for name, out := range map[string]string{"markdown": md, "sarif": string(sarif)} {
		if strings.Contains(out, "INTERNAL_SYMBOL_NEVER_IN_PRGATE_REPORT") || strings.Contains(out, "Stage 1: DevMap Structural Index") {
			t.Fatalf("prgate %s leaked internal symbol or Stage 1 index", name)
		}
	}
}

func TestStage1IndexIsNotCompleteOverACutBlast(t *testing.T) {
	blast := &devmap.Blast{
		Complete:   true,
		Truncation: &devmap.BlastTruncation{ArraysTotal: 1, Arrays: []devmap.BlastTruncatedArray{{Pointer: "/seeds", Kept: 0, Total: 9}}},
	}
	idx := slice.BuildStructuralIndex(slice.IndexInput{Blast: blast})
	if idx.Complete || !slices.Contains(idx.Unavailable, "result_truncated") {
		t.Fatalf("index over a cut blast: complete=%t unavailable=%v", idx.Complete, idx.Unavailable)
	}
}
