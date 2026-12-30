package prgate

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

const (
	testBase = "1111111111111111111111111111111111111111"
	testHead = "2222222222222222222222222222222222222222"
)

func cleanBlast() *devmap.Blast {
	return &devmap.Blast{
		Change:       testBase + ".." + testHead,
		Complete:     true,
		ChangedFiles: []devmap.BlastChangedFile{{Path: "pkg/a.go", Status: "modified"}},
		Seeds:        []devmap.BlastSeed{{FilePath: "pkg/a.go", QualifiedName: "SECRET_SYMBOL_NAME_DO_NOT_LEAK", StartLine: 1, EndLine: 5}},
		Impacted:     []devmap.BlastImpact{{Distance: 1, FilePath: "pkg/b.go", QualifiedName: "IMPACTED_SYMBOL_DO_NOT_LEAK"}},
		Tests:        []devmap.BlastTest{{Distance: 1, Path: "pkg/a_test.go"}},
		Unattributed: []devmap.BlastUnattributed{},
		Unavailable:  []devmap.BlastUnavailable{},
	}
}

func cleanRange() verify.RangeResult {
	return verify.RangeResult{
		Status:       "verified",
		Passed:       true,
		GateMode:     "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		ChangedFiles: []string{"pkg/a.go"},
		RigorApplied: []string{"secret_scan", "stub_detection", "substance"},
	}
}

func TestQualifyBlastContractTable(t *testing.T) {
	depth, reached := 3, 250

	// 1. Default tiered policy: impact_incomplete, affected_tests_incomplete, and
	// no_post_image_lines are hard Degraded; owners_unavailable and
	// outside_every_symbol stay in Notices.
	b := cleanBlast()
	b.Complete = false
	b.Unavailable = []devmap.BlastUnavailable{
		{Kind: "impact_incomplete", Depth: &depth, Reached: &reached},
		{Kind: "affected_tests_incomplete"},
		{Kind: "owners_unavailable"},
		{Kind: "change_unattributed"},
	}
	b.Unattributed = []devmap.BlastUnattributed{
		{Path: "pkg/const.go", Reason: "outside_every_symbol", NearestSymbol: "PRIVATE_CONST_SYMBOL"},
		{Path: "pkg/deleted.go", Reason: "no_post_image_lines"},
	}
	q := QualifyBlast(b, nil, testHead)
	if q.Error || len(q.Degraded) != 3 || len(q.Notices) != 2 {
		t.Fatalf("tiered default blast: err=%t degraded=%+v notices=%+v", q.Error, q.Degraded, q.Notices)
	}
	if q.CompletenessTier != BlastCompletenessTierDefault || q.FullSuiteVerified || q.FullSuiteFallback != FullSuiteFallbackNone {
		t.Fatalf("tiered metadata: %+v", q)
	}
	// NearestSymbol must never appear in notices or degraded items.
	for _, n := range q.Notices {
		if strings.Contains(n.Message, "PRIVATE_CONST_SYMBOL") {
			t.Fatalf("leaked NearestSymbol in notice: %+v", n)
		}
	}
	for _, d := range q.Degraded {
		if strings.Contains(d.Message, "PRIVATE_CONST_SYMBOL") {
			t.Fatalf("leaked NearestSymbol in degraded: %+v", d)
		}
	}

	// 1b. Strict unattributed policy promotes outside_every_symbol to Degraded,
	// while keeping owners_unavailable in Notices.
	qStrict := QualifyBlastWithPolicy(b, nil, testHead, BlastPolicy{StrictUnattributed: true})
	if qStrict.Error || len(qStrict.Degraded) != 4 || len(qStrict.Notices) != 1 {
		t.Fatalf("strict unattributed blast: err=%t degraded=%+v notices=%+v", qStrict.Error, qStrict.Degraded, qStrict.Notices)
	}
	if qStrict.CompletenessTier != BlastCompletenessTierStrict {
		t.Fatalf("strict tier = %q, want %q", qStrict.CompletenessTier, BlastCompletenessTierStrict)
	}

	// 1c. Trusted full-suite fallback matching headSHA converts impact_incomplete,
	// affected_tests_incomplete, and no_post_image_lines into audited Notices.
	qFallback := QualifyBlastWithPolicy(b, nil, testHead, BlastPolicy{FullSuiteVerifiedSHA: testHead})
	if qFallback.Error || len(qFallback.Degraded) != 0 || len(qFallback.Notices) != 5 {
		t.Fatalf("fallback blast: err=%t degraded=%+v notices=%+v", qFallback.Error, qFallback.Degraded, qFallback.Notices)
	}
	if !qFallback.FullSuiteVerified || qFallback.FullSuiteFallback != FullSuiteFallbackApplied || qFallback.FallbackResolved != 3 {
		t.Fatalf("fallback metadata: %+v", qFallback)
	}

	// 1d. Unexplained Complete=false -> Degraded (never waived by full-suite fallback).
	bUnexplained := cleanBlast()
	bUnexplained.Complete = false
	qUnexplained := QualifyBlastWithPolicy(bUnexplained, nil, testHead, BlastPolicy{FullSuiteVerifiedSHA: testHead})
	if qUnexplained.Error || len(qUnexplained.Degraded) != 1 || qUnexplained.Degraded[0].Code != BlastDegIncompleteUnexplained {
		t.Fatalf("unexplained incomplete blast: err=%t degraded=%+v", qUnexplained.Error, qUnexplained.Degraded)
	}

	// 2. Non-waivable degraded unattributed reasons: file_not_indexed, basis_mismatch,
	// content_unavailable, beyond_end_of_file, unknown (even with full-suite fallback).
	for _, reason := range []string{"file_not_indexed", "basis_mismatch", "content_unavailable", "beyond_end_of_file", "future_unknown_reason"} {
		t.Run("unattributed_"+reason, func(t *testing.T) {
			b := cleanBlast()
			b.Complete = false
			b.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
			b.Unattributed = []devmap.BlastUnattributed{{Path: "pkg/x.go", Reason: reason}}
			q := QualifyBlastWithPolicy(b, nil, testHead, BlastPolicy{FullSuiteVerifiedSHA: testHead})
			if q.Error || len(q.Degraded) != 1 {
				t.Fatalf("reason %s: err=%t degraded=%+v", reason, q.Error, q.Degraded)
			}
		})
	}

	// 3. Unknown unavailable kind -> degraded.
	bUnknown := cleanBlast()
	bUnknown.Unavailable = []devmap.BlastUnavailable{{Kind: "new_future_limit"}}
	qUnknown := QualifyBlast(bUnknown, nil, testHead)
	if qUnknown.Error || len(qUnknown.Degraded) != 1 || qUnknown.Degraded[0].Code != BlastDegUnknownUnavailable {
		t.Fatalf("unknown unavailable: err=%t degraded=%+v", qUnknown.Error, qUnknown.Degraded)
	}

	// 4. Error cases: blastErr, head mismatch, unattributed disagreement, invalid path.
	if q := QualifyBlast(nil, errors.New("decode failed"), testHead); !q.Error || q.ErrorCode != BlastErrUnavailable {
		t.Fatalf("blastErr: %+v", q)
	}
	bWrongHead := cleanBlast()
	bWrongHead.Change = testBase + ".." + strings.Repeat("9", 40)
	if q := QualifyBlast(bWrongHead, nil, testHead); !q.Error || q.ErrorCode != BlastErrHeadMismatch {
		t.Fatalf("head mismatch: %+v", q)
	}
	bDisagree := cleanBlast()
	bDisagree.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	bDisagree.Unattributed = nil
	if q := QualifyBlast(bDisagree, nil, testHead); !q.Error || q.ErrorCode != BlastErrUnattributedMismatch {
		t.Fatalf("unattributed disagree: %+v", q)
	}
	bTraversal := cleanBlast()
	bTraversal.Tests = []devmap.BlastTest{{Distance: 1, Path: "../escape_test.go"}}
	if q := QualifyBlast(bTraversal, nil, testHead); !q.Error || q.ErrorCode != BlastErrInvalidPath {
		t.Fatalf("traversal path: %+v", q)
	}

	// 5. Pure rename and deleted file -> Degraded; binary no_post_image_lines -> Notice only.
	bRenamed := cleanBlast()
	bRenamed.Complete = false
	bRenamed.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	bRenamed.Unattributed = []devmap.BlastUnattributed{{Path: "pkg/new.go", Reason: "file_renamed", From: "pkg/old.go"}}
	qRenamed := QualifyBlast(bRenamed, nil, testHead)
	if qRenamed.Error || len(qRenamed.Degraded) != 1 || qRenamed.Degraded[0].Code != BlastDegFileRenamed || len(qRenamed.Notices) != 0 {
		t.Fatalf("file_renamed: err=%t degraded=%+v notices=%+v", qRenamed.Error, qRenamed.Degraded, qRenamed.Notices)
	}

	bDeleted := cleanBlast()
	bDeleted.Complete = false
	bDeleted.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	bDeleted.Unattributed = []devmap.BlastUnattributed{{Path: "pkg/gone.go", Reason: "no_post_image_lines", Status: "deleted"}}
	qDeleted := QualifyBlast(bDeleted, nil, testHead)
	if qDeleted.Error || len(qDeleted.Degraded) != 1 || qDeleted.Degraded[0].Code != BlastDegFileDeleted || len(qDeleted.Notices) != 0 {
		t.Fatalf("deleted no_post_image_lines: err=%t degraded=%+v notices=%+v", qDeleted.Error, qDeleted.Degraded, qDeleted.Notices)
	}

	bBinary := cleanBlast()
	bBinary.Complete = false
	bBinary.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	bBinary.Unattributed = []devmap.BlastUnattributed{{Path: "assets/logo.png", Reason: "no_post_image_lines", Status: "binary"}}
	qBinary := QualifyBlast(bBinary, nil, testHead)
	if qBinary.Error || len(qBinary.Degraded) != 0 || len(qBinary.Notices) != 1 || qBinary.Notices[0].Code != BlastNoticeNoPostImageLines {
		t.Fatalf("binary no_post_image_lines: err=%t degraded=%+v notices=%+v", qBinary.Error, qBinary.Degraded, qBinary.Notices)
	}

	bBadFrom := cleanBlast()
	bBadFrom.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	bBadFrom.Unattributed = []devmap.BlastUnattributed{{Path: "pkg/new.go", Reason: "file_renamed", From: "../old.go"}}
	if q := QualifyBlast(bBadFrom, nil, testHead); !q.Error || q.ErrorCode != BlastErrInvalidPath {
		t.Fatalf("invalid from path: %+v", q)
	}
}

func TestEvaluateExitCodesAndFailClosedContract(t *testing.T) {
	// Pass -> 0, status success.
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: cleanBlast(),
	})
	if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass || rep.StatusState != "success" || !rep.ShouldPost {
		t.Fatalf("pass report = %+v", rep)
	}
	if rep.Coverage.Status != "not measured" {
		t.Fatalf("coverage status = %q, want not measured", rep.Coverage.Status)
	}

	// Blocking finding -> 1, status failure.
	f := "pkg/a.go"
	ln := 10
	rngFail := cleanRange()
	rngFail.Status = "blocked"
	rngFail.Passed = false
	rngFail.BlockingGapCount = 1
	rngFail.Gaps = []verify.Gap{{
		ID: "GAP-1", Severity: "critical", GapType: "security_risk",
		Description: "RAW_DESC_SECRET_VALUE", Evidence: []string{"token=[REDACTED]"},
		RecommendedFix: "RAW_FIX_SECRET", Blocking: true, File: &f, Line: &ln,
	}}
	repFail := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rngFail, Blast: cleanBlast(),
	})
	if repFail.Outcome != OutcomeFailure || repFail.ExitCode != ExitFail || repFail.StatusState != "failure" {
		t.Fatalf("fail report = %+v", repFail)
	}

	// Degraded -> 2, status error (NEVER neutral!).
	rngDeg := cleanRange()
	rngDeg.Status = "degraded"
	rngDeg.Passed = false
	rngDeg.Degraded = []verify.RangeDegraded{{Code: verify.DegradedSensitivePathChanged, Path: ".gitattributes"}}
	repDeg := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rngDeg, Blast: cleanBlast(),
	})
	if repDeg.Outcome != OutcomeError || repDeg.ExitCode != ExitError || repDeg.StatusState != "error" {
		t.Fatalf("degraded report = %+v", repDeg)
	}

	// Mode off -> skipped, ShouldPost=false, StatusState="", exit 0.
	repOff := Evaluate(EvalInput{Mode: "off", BaseSHA: testBase, HeadSHA: testHead})
	if repOff.Outcome != OutcomeSkipped || repOff.ExitCode != ExitPass || repOff.ShouldPost || repOff.StatusState != "" {
		t.Fatalf("off report = %+v", repOff)
	}

	// Checkout head mismatch -> error, exit 2.
	repMismatch := Evaluate(EvalInput{Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, CheckoutMismatch: true})
	if repMismatch.Outcome != OutcomeError || repMismatch.ExitCode != ExitError || repMismatch.ErrorCode != "checkout_head_mismatch" {
		t.Fatalf("mismatch report = %+v", repMismatch)
	}

	// Defence in depth (#5): Range.Status != "verified" or !Range.Passed must never yield success.
	rngNotVerified := cleanRange()
	rngNotVerified.Status = "degraded"
	rngNotVerified.Passed = false
	repNotVerified := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rngNotVerified, Blast: cleanBlast(),
	})
	if repNotVerified.Outcome != OutcomeError || repNotVerified.ExitCode != ExitError || repNotVerified.ErrorCode != "range_not_verified" {
		t.Fatalf("non-verified range yielded %+v", repNotVerified)
	}

	// Cross-check (#6): blast.ChangedFiles disagrees with range.ChangedFiles -> error, exit 2.
	bMismatchFiles := cleanBlast()
	bMismatchFiles.ChangedFiles = []devmap.BlastChangedFile{{Path: "pkg/other.go", Status: "modified"}}
	repFilesMismatch := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bMismatchFiles,
	})
	if repFilesMismatch.Outcome != OutcomeError || repFilesMismatch.ExitCode != ExitError || repFilesMismatch.ErrorCode != "blast_changed_files_mismatch" {
		t.Fatalf("blast changed files mismatch yielded %+v", repFilesMismatch)
	}
}

func TestPrivacyNoSecretOrSymbolOrStderrLeaks(t *testing.T) {
	path := "pkg/a.go"
	secretPath := ".env.production"
	line := 7
	rng := cleanRange()
	rng.Status = "blocked"
	rng.Passed = false
	rng.RigorErrorDetail = "STDERR_LEAK_SENTINEL"
	rng.Gaps = []verify.Gap{
		{
			ID: "GAP-STUB", Severity: "high", GapType: "stub_detected",
			Description: "STUB_DESC_SENTINEL", Evidence: []string{"PR_SOURCE_LINE_SENTINEL"},
			RecommendedFix: "FIX_SENTINEL", Blocking: true, File: &path, Line: &line,
		},
		{
			ID: "GAP-SEC", Severity: "critical", GapType: "security_risk",
			Description: "SEC_DESC_SENTINEL", Evidence: []string{"SECRET_EVIDENCE_SENTINEL"},
			RecommendedFix: "SEC_FIX_SENTINEL", Blocking: true, File: &secretPath, Line: &line,
		},
	}

	b := cleanBlast()
	b.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	b.Unattributed = []devmap.BlastUnattributed{{
		Path: "pkg/a.go", Reason: "outside_every_symbol", NearestSymbol: "NEAREST_SYMBOL_SENTINEL",
	}}

	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b,
	})

	md := RenderMarkdown(rep)
	sarifBytes, err := RenderSARIF(rep)
	if err != nil {
		t.Fatal(err)
	}
	sarif := string(sarifBytes)
	ann := strings.Join(RenderAnnotations(rep), "\n")
	jsonBytes, err := RenderJSON(rep)
	if err != nil {
		t.Fatal(err)
	}
	js := string(jsonBytes)

	leaks := []string{
		"SECRET_SYMBOL_NAME_DO_NOT_LEAK",
		"IMPACTED_SYMBOL_DO_NOT_LEAK",
		"NEAREST_SYMBOL_SENTINEL",
		"STUB_DESC_SENTINEL",
		"PR_SOURCE_LINE_SENTINEL",
		"FIX_SENTINEL",
		"SEC_DESC_SENTINEL",
		"SEC_FIX_SENTINEL",
		"STDERR_LEAK_SENTINEL",
		"SECRET_EVIDENCE_SENTINEL",
		".env.production",
	}
	for _, sentinel := range leaks {
		if strings.Contains(md, sentinel) {
			t.Errorf("Markdown leaked %q:\n%s", sentinel, md)
		}
		if strings.Contains(sarif, sentinel) {
			t.Errorf("SARIF leaked %q:\n%s", sentinel, sarif)
		}
		if strings.Contains(ann, sentinel) {
			t.Errorf("Annotations leaked %q:\n%s", sentinel, ann)
		}
		if strings.Contains(js, sentinel) {
			t.Errorf("JSON leaked %q:\n%s", sentinel, js)
		}
	}
	if !strings.HasPrefix(md, StickyMarker+"\n") {
		t.Fatalf("Markdown missing sticky marker prefix")
	}
}

func TestHostileFileNamesEscapedAcrossAllRenderers(t *testing.T) {
	hostilePaths := []string{
		"dir/nl\n::error::pwn.go",
		"dir/cr\r::add-mask::secret.go",
		"dir/pct%0A%25file.go",
		"dir/backtick`inject`.go",
		"dir/mention@victim.go",
		"dir/entity&#64;team.go",
		"www.evil.tld/x.go",
		"dir/html<details><script>alert(1)</script>.go",
		"dir/table|break|[link](evil.test).go",
		"../etc/passwd",
		"/etc/shadow",
	}

	rng := cleanRange()
	rng.Status = "blocked"
	rng.Passed = false
	for i, hp := range hostilePaths {
		p := hp
		ln := i + 1
		rng.Gaps = append(rng.Gaps, verify.Gap{
			ID: fmt.Sprintf("GAP-%d", i), Severity: "high", GapType: "stub_detected",
			Blocking: true, File: &p, Line: &ln,
		})
	}

	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: cleanBlast(),
	})

	md := RenderMarkdown(rep)
	for _, forbidden := range []string{"<script>", "<details>", "::error::pwn", "::add-mask::", "../etc/passwd", "/etc/shadow"} {
		if strings.Contains(md, forbidden) {
			t.Errorf("Markdown contains unescaped hostile sequence %q:\n%s", forbidden, md)
		}
	}
	// Every path must be rendered inside a backtick code span so @mentions,
	// HTML entities, autolinks (www.evil.tld/x), and emphasis never fire.
	for _, wantCodeSpan := range []string{
		"`dir/mention@victim.go:5`",
		"`dir/entity&#64;team.go:6`",
		"`www.evil.tld/x.go:7`",
		"`dir/backtick\\x60inject\\x60.go:4`",
		"`dir/table\\|break\\|[link](evil.test).go:9`",
	} {
		if !strings.Contains(md, wantCodeSpan) {
			t.Errorf("Markdown missing code-span escaped location %q:\n%s", wantCodeSpan, md)
		}
	}

	anns := RenderAnnotations(rep)
	for _, a := range anns {
		if strings.ContainsAny(a, "\r\n") {
			t.Errorf("annotation contains raw line break: %q", a)
		}
		if strings.Contains(a, "../etc/passwd") || strings.Contains(a, "/etc/shadow") {
			t.Errorf("annotation emitted traversal/absolute path: %q", a)
		}
	}

	sarifBytes, err := RenderSARIF(rep)
	if err != nil {
		t.Fatal(err)
	}
	var parsed map[string]any
	if err := json.Unmarshal(sarifBytes, &parsed); err != nil {
		t.Fatalf("SARIF invalid JSON: %v", err)
	}
	if parsed["version"] != "2.1.0" {
		t.Fatalf("SARIF version = %v, want 2.1.0", parsed["version"])
	}
	if strings.Contains(string(sarifBytes), "../etc/passwd") || strings.Contains(string(sarifBytes), "/etc/shadow") {
		t.Fatalf("SARIF emitted traversal/absolute URI:\n%s", sarifBytes)
	}
}

func TestDeterminismAndCaps(t *testing.T) {
	rng := cleanRange()
	rng.Status = "blocked"
	rng.Passed = false
	for i := 0; i < 120; i++ {
		p := fmt.Sprintf("pkg/very_long_directory_name_for_cap_testing_%03d/file_%03d.go", i, i)
		ln := i + 1
		rng.Gaps = append(rng.Gaps, verify.Gap{
			ID: fmt.Sprintf("GAP-%03d", i), Severity: "high", GapType: "stub_detected",
			Blocking: true, File: &p, Line: &ln,
		})
	}
	in := EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: cleanBlast(),
	}
	r1 := Evaluate(in)
	r2 := Evaluate(in)

	j1, _ := RenderJSON(r1)
	j2, _ := RenderJSON(r2)
	if !bytes.Equal(j1, j2) {
		t.Fatal("RenderJSON is not deterministic")
	}
	m1, m2 := RenderMarkdown(r1), RenderMarkdown(r2)
	if m1 != m2 {
		t.Fatal("RenderMarkdown is not deterministic")
	}
	if len(m1) >= 65536 {
		t.Fatalf("Markdown length %d >= 65536", len(m1))
	}
	s1, _ := RenderSARIF(r1)
	s2, _ := RenderSARIF(r2)
	if !bytes.Equal(s1, s2) {
		t.Fatal("RenderSARIF is not deterministic")
	}
	anns := RenderAnnotations(r1)
	if len(anns) > MaxAnnotations {
		t.Fatalf("annotations count %d > %d", len(anns), MaxAnnotations)
	}
}

func TestRenderScrubbedCatchesPlantedTokensAndFailsClosed(t *testing.T) {
	ctx := context.Background()
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	ghpTok := "ghp_" + strings.Repeat("A1b2C3d4", 4) + "abcd"
	pemHdr := "-----BEGIN " + "RSA PRIVATE KEY-----"

	// Plant secret-like tokens directly in a finding path and security evidence
	// to verify defense-in-depth egress scrubbing across every output surface.
	plantedPath := "fixtures/" + awsKey + "/" + ghpTok + ".go"
	line := 4
	rng := cleanRange()
	rng.Status = "blocked"
	rng.Passed = false
	rng.ChangedFiles = []string{plantedPath}
	rng.Gaps = []verify.Gap{{
		ID:       "GAP-PLANTED",
		Severity: "critical",
		GapType:  "security_risk",
		Evidence: []string{"raw " + awsKey + " and " + pemHdr},
		Blocking: true,
		File:     &plantedPath,
		Line:     &line,
	}}
	b := cleanBlast()
	b.ChangedFiles = []devmap.BlastChangedFile{{Path: plantedPath, Status: "modified"}}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b,
	})

	// 1. Pure-Go fallback scrubber (nil Scrubber) must strip every planted token
	// across Markdown, SARIF, JSON, and annotations while preserving validity.
	out, err := RenderScrubbed(ctx, rep, nil)
	if err != nil {
		t.Fatalf("RenderScrubbed(fallback) error: %v", err)
	}
	for _, secret := range []string{awsKey, ghpTok, pemHdr} {
		if strings.Contains(out.Markdown, secret) {
			t.Errorf("scrubbed Markdown leaked %q:\n%s", secret, out.Markdown)
		}
		if strings.Contains(string(out.SARIF), secret) {
			t.Errorf("scrubbed SARIF leaked %q:\n%s", secret, out.SARIF)
		}
		if strings.Contains(string(out.JSON), secret) {
			t.Errorf("scrubbed JSON leaked %q:\n%s", secret, out.JSON)
		}
		if strings.Contains(strings.Join(out.Annotations, "\n"), secret) {
			t.Errorf("scrubbed Annotations leaked %q:\n%v", secret, out.Annotations)
		}
	}
	if !strings.HasPrefix(out.Markdown, StickyMarker+"\n") {
		t.Fatalf("scrubbed Markdown lost sticky marker:\n%s", out.Markdown)
	}
	if !json.Valid(out.SARIF) {
		t.Fatalf("scrubbed SARIF is not valid JSON:\n%s", out.SARIF)
	}
	if !json.Valid(out.JSON) {
		t.Fatalf("scrubbed JSON is not valid JSON:\n%s", out.JSON)
	}

	// 2. Directly scrubbing widened Markdown/SARIF/annotations catches PEM headers too.
	widenedMD := StickyMarker + "\nleaked " + pemHdr + " and " + awsKey + "\n"
	scrubMD, err := ScrubMarkdown(ctx, widenedMD, nil)
	if err != nil {
		t.Fatalf("ScrubMarkdown error: %v", err)
	}
	if strings.Contains(scrubMD, pemHdr) || strings.Contains(scrubMD, awsKey) {
		t.Fatalf("ScrubMarkdown leaked planted token: %q", scrubMD)
	}

	// 3. Failing/crashing dcredact binary must fail closed with error.
	if runtime.GOOS != "windows" {
		badBin := filepath.Join(t.TempDir(), "dcredact")
		if err := os.WriteFile(badBin, []byte("#!/bin/sh\necho crash >&2\nexit 1\n"), 0o755); err != nil {
			t.Fatal(err)
		}
		failScrubber := &redact.Scrubber{Client: redact.New(badBin), RequireBinary: true}
		if _, err := RenderScrubbed(ctx, rep, failScrubber); err == nil {
			t.Fatal("expected RenderScrubbed to fail closed when dcredact crashes")
		}
	}
}

func TestEvaluateBudgetedPartialScanExitCodes(t *testing.T) {
	// 1. Blocking secret found inside priority budget + DegradedDiffTooLarge + partial blast -> ExitFail (1).
	workflowPath := ".github/workflows/ci.yml"
	ln := 3
	rngWithSecret := cleanRange()
	rngWithSecret.Status = "blocked"
	rngWithSecret.Passed = false
	rngWithSecret.ChangedFiles = []string{".github/workflows/ci.yml", "fixtures/huge.json"}
	rngWithSecret.UnscannedPaths = []string{"fixtures/huge.json", ".env.production"}
	rngWithSecret.BlockingGapCount = 1
	rngWithSecret.Degraded = []verify.RangeDegraded{
		{Code: verify.DegradedDiffTooLarge, Detail: "unscanned_paths=2"},
	}
	rngWithSecret.Gaps = []verify.Gap{{
		ID: "GAP-SEC-1", Severity: "critical", GapType: "security_risk",
		Description: "secret", Evidence: []string{"SECRET=[REDACTED]"},
		RecommendedFix: "rotate", Blocking: true, File: &workflowPath, Line: &ln,
	}}
	partialBlast := cleanBlast()
	partialBlast.Complete = false
	partialBlast.ChangedFiles = []devmap.BlastChangedFile{{Path: ".github/workflows/ci.yml", Status: "modified"}}
	partialBlast.Unavailable = []devmap.BlastUnavailable{{Kind: "partial_coverage"}}

	repFail := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rngWithSecret, Blast: partialBlast,
	})
	if repFail.Outcome != OutcomeFailure || repFail.ExitCode != ExitFail || repFail.StatusState != "failure" {
		t.Fatalf("partial scan with blocking finding: outcome=%q exit=%d state=%q err=%q",
			repFail.Outcome, repFail.ExitCode, repFail.StatusState, repFail.ErrorCode)
	}
	if len(repFail.Findings) != 1 || repFail.Findings[0].Path != workflowPath {
		t.Fatalf("expected blocking finding on %s, got %+v", workflowPath, repFail.Findings)
	}
	// Secret path spelling in UnscannedPaths must be redacted.
	if len(repFail.UnscannedPaths) != 2 || repFail.UnscannedPaths[0] != "fixtures/huge.json" || repFail.UnscannedPaths[1] != "secret_path" {
		t.Fatalf("UnscannedPaths = %v, want [fixtures/huge.json secret_path]", repFail.UnscannedPaths)
	}

	// 2. Zero blocking findings in partial scan -> ExitError (2) because DegradedDiffTooLarge is present.
	rngCleanPartial := cleanRange()
	rngCleanPartial.Status = "degraded"
	rngCleanPartial.Passed = false
	rngCleanPartial.ChangedFiles = []string{".github/workflows/ci.yml", "fixtures/huge.json"}
	rngCleanPartial.UnscannedPaths = []string{"fixtures/huge.json"}
	rngCleanPartial.Degraded = []verify.RangeDegraded{
		{Code: verify.DegradedDiffTooLarge, Detail: "unscanned_paths=1"},
	}
	repErr := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rngCleanPartial, Blast: partialBlast,
	})
	if repErr.Outcome != OutcomeError || repErr.ExitCode != ExitError || repErr.StatusState != "error" {
		t.Fatalf("partial scan with zero findings: outcome=%q exit=%d state=%q",
			repErr.Outcome, repErr.ExitCode, repErr.StatusState)
	}
}

func TestRenderScrubbedPopulatesScrubbedReportAndFailsClosed(t *testing.T) {
	ctx := context.Background()
	ghpTok := "ghp_" + strings.Repeat("Z9y8X7w6", 4) + "1234"
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"

	rep := Report{
		Schema:  SchemaVersion,
		Outcome: OutcomeFailure,
		Mode:    "enforce",
		BaseSHA: testBase,
		HeadSHA: testHead,
		Summary: SummaryCounts{
			ChangedFiles:     2,
			BlockingFindings: 1,
			Degraded:         1,
		},
		Findings: []FindingItem{
			{
				ID:       "GAP-1",
				GapType:  "security_risk",
				Severity: "critical",
				Blocking: true,
				Path:     "pkg/auth/client.go",
				Line:     19,
				Message:  "embedded token " + ghpTok + " in finding",
			},
		},
		Degraded: []DegradedItem{
			{
				Code:    "scan_degraded",
				Path:    "pkg/auth/config.go",
				Message: "failed near " + awsKey + " and " + ghpTok,
			},
		},
	}

	// 1. RenderScrubbed populates RenderedOutputs.Report from scrubbed JSON.
	out, err := RenderScrubbed(ctx, rep, nil)
	if err != nil {
		t.Fatalf("RenderScrubbed error: %v", err)
	}
	scrubbed := out.Report.Report()
	if len(scrubbed.Findings) != 1 || len(scrubbed.Degraded) != 1 {
		t.Fatalf("expected scrubbed report to preserve findings/degraded counts, got findings=%d degraded=%d",
			len(scrubbed.Findings), len(scrubbed.Degraded))
	}
	for _, secret := range []string{ghpTok, awsKey} {
		if strings.Contains(scrubbed.Findings[0].Message, secret) {
			t.Errorf("ScrubbedReport finding message leaked %q: %q", secret, scrubbed.Findings[0].Message)
		}
		if strings.Contains(scrubbed.Degraded[0].Message, secret) {
			t.Errorf("ScrubbedReport degraded message leaked %q: %q", secret, scrubbed.Degraded[0].Message)
		}
	}

	// Verify Report() returns an isolated copy (mutating caller slice does not alter ScrubbedReport).
	scrubbed.Findings[0].Message = "mutated"
	if out.Report.Report().Findings[0].Message == "mutated" {
		t.Fatal("ScrubbedReport.Report() must return a read-only copy")
	}

	// 2. RequireBinary with nil Client fails closed.
	if _, err := RenderScrubbed(ctx, rep, &redact.Scrubber{RequireBinary: true}); err == nil {
		t.Fatal("expected RenderScrubbed to fail closed when RequireBinary is true and Client is nil")
	}

	// 3. Valid JSON that cannot unmarshal into Report fails closed.
	if runtime.GOOS != "windows" {
		badJSONBin := filepath.Join(t.TempDir(), "dcredact")
		script := "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"ok\":true,\"id\":\"dc-redact\",\"component\":\"dcredact\",\"schema_version\":1,\"redaction_ran\":true,\"text\":\"{\\\"summary\\\":\\\"not-an-object\\\"}\"}'\n"
		if err := os.WriteFile(badJSONBin, []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}
		scrubber := &redact.Scrubber{Client: redact.New(badJSONBin), RequireBinary: true}
		if _, err := RenderScrubbed(ctx, rep, scrubber); err == nil {
			t.Fatal("expected RenderScrubbed to fail closed when scrubbed JSON cannot unmarshal into Report")
		}
	}
}

func TestEvaluateBreakingChangeFindingsAndDegraded(t *testing.T) {
	// 1. Removed symbol + signature change with callers + API shape mismatch -> ExitFail (1), blocking findings, no symbol leakage.
	rep := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		Previews: []PreviewCheckResult{
			{
				Path: "pkg/a.go",
				Report: &devmap.PreviewReport{
					FilePath:        "pkg/a.go",
					ParseStatus:     "Clean",
					DeltaAvailable:  true,
					FileIsIndexed:   true,
					ComparedAgainst: "disk",
					Symbols: []devmap.PreviewSymbol{
						{SymbolName: "DeletedSecretSym", QualifiedName: "pkg/a.go::DeletedSecretSym", Kind: "function", Change: devmap.PreviewChangeRemoved},
						{SymbolName: "ChangedSigWithCaller", QualifiedName: "pkg/a.go::ChangedSigWithCaller", Kind: "function", Change: devmap.PreviewChangeSignatureChanged},
						{SymbolName: "ChangedSigNoCaller", QualifiedName: "pkg/a.go::ChangedSigNoCaller", Kind: "function", Change: devmap.PreviewChangeSignatureChanged},
					},
					BrokenCallers: devmap.PreviewCallersPage{
						Items: []devmap.PreviewCaller{
							{TargetSymbol: "pkg/a.go::ChangedSigWithCaller", CallerFile: "pkg/b.go", CallerSymbol: "pkg/b.go::Caller", Confidence: 0.95},
						},
						Shown: 1,
						Total: 1,
					},
				},
			},
		},
		ShapeCheck: &devmap.ShapeCheckReport{
			MismatchCount: 1,
			Mismatches: []devmap.ShapeCheckItem{
				{
					Route:            "/api/secret-route",
					Verb:             "GET",
					RouteID:          "GET /api/secret-route",
					MissingInHandler: []string{"secret_field"},
					Mismatch:         true,
					Verdict:          "mismatch",
					ConsumerCount:    2,
				},
			},
			Scan: devmap.RouteScanStatus{Complete: true},
		},
	})

	if rep.ExitCode != ExitFail || rep.Outcome != OutcomeFailure {
		t.Fatalf("expected ExitFail (1), got exit=%d outcome=%s", rep.ExitCode, rep.Outcome)
	}
	if rep.Summary.BlockingFindings != 3 {
		t.Fatalf("expected 3 blocking findings (removed, sig-with-caller, shape-mismatch), got %d: %+v", rep.Summary.BlockingFindings, rep.Findings)
	}
	gotTypes := map[string]bool{}
	for _, f := range rep.Findings {
		gotTypes[f.GapType] = true
	}
	for _, want := range []string{"breaking_symbol_removed", "breaking_signature_changed", "api_shape_mismatch"} {
		if !gotTypes[want] {
			t.Errorf("missing expected gap_type %q in %+v", want, rep.Findings)
		}
	}

	// Verify privacy: Markdown, SARIF, and annotations must never leak symbol names or route fields.
	md := RenderMarkdown(rep)
	sarifBytes, err := RenderSARIF(rep)
	if err != nil {
		t.Fatalf("RenderSARIF: %v", err)
	}
	anns := strings.Join(RenderAnnotations(rep), "\n")
	for _, forbidden := range []string{"DeletedSecretSym", "ChangedSigWithCaller", "secret_field", "/api/secret-route"} {
		if strings.Contains(md, forbidden) || strings.Contains(string(sarifBytes), forbidden) || strings.Contains(anns, forbidden) {
			t.Errorf("leaked forbidden token %q in rendered output", forbidden)
		}
	}

	// 2. Preview parse failure -> Degraded (ExitError = 2).
	parseFail := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		Previews: []PreviewCheckResult{
			{
				Path: "pkg/a.go",
				Report: &devmap.PreviewReport{
					FilePath:        "pkg/a.go",
					ParseStatus:     "Failed",
					DeltaAvailable:  false,
					FileIsIndexed:   true,
					ComparedAgainst: "disk",
				},
			},
		},
	})
	if parseFail.ExitCode != ExitError || parseFail.Outcome != OutcomeError {
		t.Fatalf("parse failure should degrade with exit 2, got exit=%d outcome=%s", parseFail.ExitCode, parseFail.Outcome)
	}

	// 3. Skipped source file (e.g. wall-clock timeout) -> Degraded (ExitError = 2).
	skipped := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		Previews: []PreviewCheckResult{
			{Path: "pkg/a.go", Skipped: true},
		},
	})
	if skipped.ExitCode != ExitError || skipped.Outcome != OutcomeError {
		t.Fatalf("skipped preview file should degrade with exit 2, got exit=%d outcome=%s", skipped.ExitCode, skipped.Outcome)
	}

	// 4. Incomplete shape-check scan -> Degraded (ExitError = 2).
	incompleteShape := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		ShapeCheck: &devmap.ShapeCheckReport{
			Scan: devmap.RouteScanStatus{Complete: false, Truncated: true},
		},
	})
	if incompleteShape.ExitCode != ExitError || incompleteShape.Outcome != OutcomeError {
		t.Fatalf("incomplete shape-check should degrade with exit 2, got exit=%d outcome=%s", incompleteShape.ExitCode, incompleteShape.Outcome)
	}
}

func TestEvaluateTieredBlastPolicyAndFallback(t *testing.T) {
	depth, reached := 3, 500

	// 1. Each hard blast completeness gap fails closed with OutcomeError (exit 2) without fallback proof.
	hardCases := []struct {
		name  string
		setup func(*devmap.Blast)
		code  string
	}{
		{
			name: "impact_incomplete",
			setup: func(b *devmap.Blast) {
				b.Complete = false
				b.Unavailable = []devmap.BlastUnavailable{{Kind: "impact_incomplete", Depth: &depth, Reached: &reached}}
			},
			code: BlastDegImpactIncomplete,
		},
		{
			name: "affected_tests_incomplete",
			setup: func(b *devmap.Blast) {
				b.Complete = false
				b.Unavailable = []devmap.BlastUnavailable{{Kind: "affected_tests_incomplete"}}
			},
			code: BlastDegTestsIncomplete,
		},
		{
			name: "no_post_image_lines",
			setup: func(b *devmap.Blast) {
				b.Complete = false
				b.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
				b.Unattributed = []devmap.BlastUnattributed{{Path: "pkg/a.go", Reason: "no_post_image_lines"}}
			},
			code: BlastDegNoPostImageLines,
		},
	}

	for _, tc := range hardCases {
		t.Run("hard_gap_"+tc.name, func(t *testing.T) {
			b := cleanBlast()
			tc.setup(b)

			// Without full-suite fallback -> OutcomeError, exit 2.
			rep := Evaluate(EvalInput{
				Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
				Range: cleanRange(), Blast: b,
			})
			if rep.Outcome != OutcomeError || rep.ExitCode != ExitError || rep.StatusState != "error" {
				t.Fatalf("expected OutcomeError/exit 2, got %+v", rep)
			}
			if rep.Summary.Degraded != 1 || rep.Degraded[0].Code != tc.code {
				t.Fatalf("expected degraded %s, got %+v", tc.code, rep.Degraded)
			}
			if !strings.Contains(rep.Degraded[0].Message, "full-suite verification is required") {
				t.Fatalf("expected full-suite explanation in message, got %q", rep.Degraded[0].Message)
			}

			// With trusted full-suite fallback bound to HeadSHA -> OutcomeSuccess, exit 0, audited notice.
			repFallback := Evaluate(EvalInput{
				Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
				Range: cleanRange(), Blast: b, FullSuiteVerifiedSHA: testHead,
			})
			if repFallback.Outcome != OutcomeSuccess || repFallback.ExitCode != ExitPass || repFallback.StatusState != "success" {
				t.Fatalf("expected OutcomeSuccess/exit 0 with fallback, got %+v", repFallback)
			}
			if repFallback.BlastCompletenessTier != BlastCompletenessTierDefault || !repFallback.FullSuiteVerified || repFallback.FullSuiteFallback != FullSuiteFallbackApplied {
				t.Fatalf("unexpected fallback audit metadata on Report: %+v", repFallback)
			}
			if repFallback.Blast.FallbackResolved != 1 || repFallback.Summary.Notices != 1 || repFallback.Summary.Degraded != 0 {
				t.Fatalf("unexpected fallback counts: blast=%+v summary=%+v", repFallback.Blast, repFallback.Summary)
			}
			md := RenderMarkdown(repFallback)
			for _, want := range []string{
				"- **Blast complete:** no\n",
				"- **Blast policy:** `tiered`\n",
				"- **Full-suite fallback:** applied (1 gap(s) resolved)\n",
				"| Notices | 1 |\n",
			} {
				if !strings.Contains(md, want) {
					t.Errorf("Markdown missing %q:\n%s", want, md)
				}
			}
		})
	}

	// 2. outside_every_symbol only -> OutcomeSuccess (exit 0) under default tier,
	// with visible Markdown notice row, workflow annotation, and SARIF note entry.
	bOutside := cleanBlast()
	bOutside.Complete = false
	bOutside.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	bOutside.Unattributed = []devmap.BlastUnattributed{{
		Path: "pkg/a.go", Reason: "outside_every_symbol", NearestSymbol: "DO_NOT_LEAK_SYMBOL",
	}}
	repOutside := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bOutside,
	})
	if repOutside.Outcome != OutcomeSuccess || repOutside.ExitCode != ExitPass || repOutside.StatusState != "success" {
		t.Fatalf("outside_every_symbol default tier: got %+v", repOutside)
	}
	if repOutside.Summary.Notices != 1 || repOutside.Summary.Degraded != 0 {
		t.Fatalf("outside_every_symbol summary = %+v", repOutside.Summary)
	}
	mdOutside := RenderMarkdown(repOutside)
	for _, want := range []string{
		"- **Blast complete:** no\n",
		"- **Blast policy:** `tiered`\n",
		"- **Full-suite fallback:** not supplied\n",
		"| Notices | 1 |\n",
		"`blast_outside_every_symbol` (`pkg/a.go`)",
	} {
		if !strings.Contains(mdOutside, want) {
			t.Errorf("outside_every_symbol Markdown missing %q:\n%s", want, mdOutside)
		}
	}
	annsOutside := strings.Join(RenderAnnotations(repOutside), "\n")
	if !strings.Contains(annsOutside, "::notice file=pkg/a.go,title=devcouncil/blast_outside_every_symbol::") {
		t.Errorf("outside_every_symbol annotations missing notice:\n%s", annsOutside)
	}
	sarifOutsideBytes, err := RenderSARIF(repOutside)
	if err != nil {
		t.Fatal(err)
	}
	var sarifDoc struct {
		Runs []struct {
			Results []struct {
				RuleID    string `json:"ruleId"`
				Level     string `json:"level"`
				Locations []struct {
					PhysicalLocation struct {
						ArtifactLocation struct {
							URI string `json:"uri"`
						} `json:"artifactLocation"`
					} `json:"physicalLocation"`
				} `json:"locations"`
			} `json:"results"`
		} `json:"runs"`
	}
	if err := json.Unmarshal(sarifOutsideBytes, &sarifDoc); err != nil {
		t.Fatalf("unmarshal SARIF: %v", err)
	}
	if len(sarifDoc.Runs) != 1 || len(sarifDoc.Runs[0].Results) != 1 {
		t.Fatalf("expected 1 SARIF notice result, got %s", sarifOutsideBytes)
	}
	res := sarifDoc.Runs[0].Results[0]
	if res.RuleID != "notice/blast_outside_every_symbol" || res.Level != "note" || len(res.Locations) != 1 || res.Locations[0].PhysicalLocation.ArtifactLocation.URI != "pkg/a.go" {
		t.Fatalf("unexpected SARIF notice result: %+v", res)
	}

	// 3. --strict-unattributed promotes outside_every_symbol to Degraded -> OutcomeError, exit 2.
	repStrict := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bOutside, StrictUnattributed: true,
	})
	if repStrict.Outcome != OutcomeError || repStrict.ExitCode != ExitError || repStrict.StatusState != "error" {
		t.Fatalf("strict unattributed expected OutcomeError/exit 2, got %+v", repStrict)
	}
	if repStrict.BlastCompletenessTier != BlastCompletenessTierStrict || repStrict.Summary.Degraded != 1 || repStrict.Degraded[0].Code != BlastDegOutsideEverySymbol {
		t.Fatalf("strict unattributed report = %+v", repStrict)
	}

	// 4. Full-suite fallback SHA mismatch fails closed with full_suite_head_mismatch (exit 2).
	wrongSHA := strings.Repeat("a", 40)
	repMismatch := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: cleanBlast(), FullSuiteVerifiedSHA: wrongSHA,
	})
	if repMismatch.Outcome != OutcomeError || repMismatch.ExitCode != ExitError || repMismatch.ErrorCode != "full_suite_head_mismatch" {
		t.Fatalf("mismatched full-suite SHA expected full_suite_head_mismatch, got %+v", repMismatch)
	}

	// 5. Full-suite fallback NEVER waives file_not_indexed, basis_mismatch, range degraded checks, or blocking findings.
	for _, reason := range []string{"file_not_indexed", "basis_mismatch"} {
		bNonWaivable := cleanBlast()
		bNonWaivable.Complete = false
		bNonWaivable.Unavailable = []devmap.BlastUnavailable{
			{Kind: "impact_incomplete"},
			{Kind: "change_unattributed"},
		}
		bNonWaivable.Unattributed = []devmap.BlastUnattributed{{Path: "pkg/a.go", Reason: reason}}
		repNW := Evaluate(EvalInput{
			Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
			Range: cleanRange(), Blast: bNonWaivable, FullSuiteVerifiedSHA: testHead,
		})
		if repNW.Outcome != OutcomeError || repNW.ExitCode != ExitError {
			t.Fatalf("fallback must not waive %s: got %+v", reason, repNW)
		}
	}

	rngDeg := cleanRange()
	rngDeg.Status = "degraded"
	rngDeg.Passed = false
	rngDeg.Degraded = []verify.RangeDegraded{
		{Code: verify.DegradedDiffTooLarge},
		{Code: verify.DegradedSensitivePathChanged, Path: ".github/workflows/ci.yml"},
	}
	bTrunc := cleanBlast()
	bTrunc.Complete = false
	bTrunc.Unavailable = []devmap.BlastUnavailable{{Kind: "impact_incomplete"}}
	repRangeDeg := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rngDeg, Blast: bTrunc, FullSuiteVerifiedSHA: testHead,
	})
	if repRangeDeg.Outcome != OutcomeError || repRangeDeg.ExitCode != ExitError || repRangeDeg.Summary.Degraded != 2 {
		t.Fatalf("fallback must not waive range degraded checks: got %+v", repRangeDeg)
	}

	// Blocking verification findings must still return OutcomeFailure (exit 1) even with fallback proof.
	f := "pkg/a.go"
	ln := 4
	rngBlock := cleanRange()
	rngBlock.Status = "blocked"
	rngBlock.Passed = false
	rngBlock.BlockingGapCount = 1
	rngBlock.Gaps = []verify.Gap{{
		ID: "GAP-BLOCK", Severity: "critical", GapType: "security_risk",
		Blocking: true, File: &f, Line: &ln,
	}}
	repBlock := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rngBlock, Blast: bTrunc, FullSuiteVerifiedSHA: testHead,
	})
	if repBlock.Outcome != OutcomeFailure || repBlock.ExitCode != ExitFail {
		t.Fatalf("fallback must not waive blocking findings: got %+v", repBlock)
	}

	// 6. Unexplained blast.Complete == false fails closed with OutcomeError (exit 2) even with fallback proof.
	bUnexplained := cleanBlast()
	bUnexplained.Complete = false
	repUnexplained := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bUnexplained, FullSuiteVerifiedSHA: testHead,
	})
	if repUnexplained.Outcome != OutcomeError || repUnexplained.ExitCode != ExitError {
		t.Fatalf("unexplained blast.Complete=false expected OutcomeError/exit 2, got %+v", repUnexplained)
	}
}

func TestEvaluateChecksListMergesRangeAndPRGatePrivacySafely(t *testing.T) {
	rng := cleanRange()
	rng.StubASTNotApplicable = true
	rng.Checks = []verify.CheckStatus{
		{Name: "stub_detection", Status: verify.CheckStatusPassed},
		{Name: "secret_scan", Status: verify.CheckStatusPassed},
		{Name: "assert_free_test", Status: verify.CheckStatusNotApplicable, Reason: "stub_ast_not_applicable"},
		{Name: "diff_coverage", Status: verify.CheckStatusNotRun, Reason: "coverage_profile_not_supplied"},
		{Name: "devmap_cone", Status: verify.CheckStatusNotApplicable, Reason: "not_configured"},
		{Name: "binary_secret_scan", Status: verify.CheckStatusNotApplicable, Reason: "no_binary_paths"},
	}

	rep := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        rng,
		Blast:        cleanBlast(),
		Previews: []PreviewCheckResult{
			{Path: "pkg/a.go", Err: errors.New("RAW_PREVIEW_STDERR_SENTINEL /secret/path.go")},
		},
		ShapeCheck: &devmap.ShapeCheckReport{
			Scan: devmap.RouteScanStatus{Complete: true},
			Mismatches: []devmap.ShapeCheckItem{
				{RouteID: "GET /api/v1/items", Mismatch: true},
			},
		},
		DiffCheckErr: errors.New("RAW_DIFFCHECK_STDERR_SENTINEL"),
		Breaking: &devmap.BreakingCheckReport{
			Schema:  "devmap.breaking/v1",
			Verdict: "clean",
		},
		DiagnosticsErr: errors.New("RAW_DIAG_STDERR_SENTINEL"),
		Collisions: &CollisionCheckResult{
			Checked:       true,
			NotesRefFound: true,
		},
	})

	// Verify sorted order and deduplication.
	byName := make(map[string]CheckStatus, len(rep.Checks))
	for i, c := range rep.Checks {
		if i > 0 && rep.Checks[i-1].Name >= c.Name {
			t.Fatalf("Report.Checks not strictly sorted by name: %+v", rep.Checks)
		}
		byName[c.Name] = c
	}

	wantStatuses := map[string]string{
		"assert_free_test":       verify.CheckStatusNotApplicable,
		"binary_secret_scan":     verify.CheckStatusNotApplicable,
		"breaking_check":         verify.CheckStatusPassed,
		"devmap_blast":           verify.CheckStatusPassed,
		"devmap_cone":            verify.CheckStatusNotApplicable,
		"devmap_diff_check":      verify.CheckStatusNotRun,
		"devmap_preview":         verify.CheckStatusNotRun,
		"devmap_shape_check":     verify.CheckStatusFailed,
		"diff_coverage":          verify.CheckStatusNotRun,
		"secret_scan":            verify.CheckStatusPassed,
		"structural_diagnostics": verify.CheckStatusNotRun,
		"stub_detection":         verify.CheckStatusPassed,
		"symbol_collisions":      verify.CheckStatusPassed,
	}
	for name, wantStatus := range wantStatuses {
		got, ok := byName[name]
		if !ok {
			t.Fatalf("missing check %q in Report.Checks: %+v", name, rep.Checks)
		}
		if got.Status != wantStatus {
			t.Errorf("check %q status = %q (reason=%q), want %q", name, got.Status, got.Reason, wantStatus)
		}
	}

	// Verify privacy invariant: raw error strings never appear in Checks.
	js, err := RenderJSON(rep)
	if err != nil {
		t.Fatal(err)
	}
	for _, sentinel := range []string{"RAW_PREVIEW_STDERR_SENTINEL", "RAW_DIFFCHECK_STDERR_SENTINEL", "RAW_DIAG_STDERR_SENTINEL", "/secret/path.go"} {
		if strings.Contains(string(js), sentinel) {
			t.Fatalf("Report JSON leaked raw error text %q:\n%s", sentinel, js)
		}
	}

	// Verify backwards-compatible v1 fields remain populated.
	if rep.Schema != SchemaVersion {
		t.Fatalf("schema = %q, want %q", rep.Schema, SchemaVersion)
	}
	if rep.Coverage.Status != "not measured" {
		t.Fatalf("coverage.status = %q, want not measured", rep.Coverage.Status)
	}
	if len(rep.GatesRun) == 0 {
		t.Fatalf("expected legacy GatesRun to remain populated")
	}
}

func TestQualifyBlastBenignNonSymbolKindEdits(t *testing.T) {
	t.Run("whitespace_comment_and_seeded_import_are_clean_and_complete", func(t *testing.T) {
		for _, kind := range []string{"whitespace", "comment", "import"} {
			b := cleanBlast()
			b.Complete = true
			b.Unattributed = []devmap.BlastUnattributed{
				{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: kind},
			}
			q := QualifyBlast(b, nil, testHead)
			if q.Error || !q.Complete || len(q.Degraded) != 0 || len(q.Notices) != 0 {
				t.Fatalf("kind=%q: got err=%t code=%q complete=%t degraded=%+v notices=%+v", kind, q.Error, q.ErrorCode, q.Complete, q.Degraded, q.Notices)
			}
		}
	})

	t.Run("unseeded_import_fails_closed_without_change_unattributed", func(t *testing.T) {
		b := cleanBlast()
		b.Seeds = nil
		b.Complete = true
		b.Unattributed = []devmap.BlastUnattributed{
			{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "import"},
		}
		q := QualifyBlast(b, nil, testHead)
		if !q.Error || q.ErrorCode != BlastErrUnattributedMismatch {
			t.Fatalf("unseeded import: got err=%t code=%q, want BlastErrUnattributedMismatch", q.Error, q.ErrorCode)
		}
	})

	t.Run("unknown_non_symbol_kind_fails_closed_without_change_unattributed", func(t *testing.T) {
		b := cleanBlast()
		b.Complete = true
		b.Unattributed = []devmap.BlastUnattributed{
			{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "future_kind"},
		}
		q := QualifyBlast(b, nil, testHead)
		if !q.Error || q.ErrorCode != BlastErrUnattributedMismatch {
			t.Fatalf("unknown non_symbol_kind: got err=%t code=%q, want BlastErrUnattributedMismatch", q.Error, q.ErrorCode)
		}
	})

	t.Run("mixed_benign_and_non_benign_emits_only_non_benign_notice", func(t *testing.T) {
		b := cleanBlast()
		b.Complete = false
		b.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
		b.Unattributed = []devmap.BlastUnattributed{
			{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "whitespace"},
			{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "comment"},
			{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "import"},
			{Path: "pkg/b.go", Reason: "outside_every_symbol"},
		}
		q := QualifyBlast(b, nil, testHead)
		if q.Error || len(q.Degraded) != 0 || len(q.Notices) != 1 {
			t.Fatalf("mixed: got err=%t degraded=%+v notices=%+v, want 1 notice", q.Error, q.Degraded, q.Notices)
		}
	})
}

// diff-check and breaking-check both report this code, and it means the same.
func TestRouteScanIncompleteIsDescribedForBreakingCheck(t *testing.T) {
	const code = "route_scan_incomplete"
	got := FixedDegradedMessage(code)
	if got != FixedDiffCheckDegradedMessage(code) || got == FixedDegradedMessage("no_such_code") {
		t.Fatalf("FixedDegradedMessage(%q) = %q", code, got)
	}
}

// The message is fixed, so it says what to look at and where the names are.
func TestRouteShapeUnprovenIsDescribed(t *testing.T) {
	const code = "route_shape_unproven"
	got := FixedDegradedMessage(code)
	if got == FixedDegradedMessage("no_such_code") || !strings.Contains(got, "devmap breaking-check") {
		t.Fatalf("FixedDegradedMessage(%q) = %q", code, got)
	}
}

func TestEvaluatePreviewsErrFailClosedAndRedacts(t *testing.T) {
	rawErr := errors.New("RAW_PREVIEWS_STAGE_ERR_SENTINEL /private/repo/secret.go")

	// 1. Stage-level PreviewsErr with nil Previews -> OutcomeError (exit 2),
	//    devmap_preview check is not_run (preview_unavailable), raw error redacted.
	rep := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		PreviewsErr:  rawErr,
	})
	if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
		t.Fatalf("PreviewsErr: got outcome=%q exit=%d, want error/2", rep.Outcome, rep.ExitCode)
	}
	if len(rep.Degraded) != 1 || rep.Degraded[0].Code != "preview_unavailable" {
		t.Fatalf("PreviewsErr degraded = %+v, want single preview_unavailable", rep.Degraded)
	}
	if rep.Degraded[0].Message != FixedDegradedMessage("preview_unavailable") {
		t.Fatalf("PreviewsErr degraded message = %q, want fixed message %q", rep.Degraded[0].Message, FixedDegradedMessage("preview_unavailable"))
	}

	var previewCheck *CheckStatus
	for i := range rep.Checks {
		if rep.Checks[i].Name == "devmap_preview" {
			previewCheck = &rep.Checks[i]
			break
		}
	}
	if previewCheck == nil || previewCheck.Status != verify.CheckStatusNotRun || previewCheck.Reason != "preview_unavailable" {
		t.Fatalf("devmap_preview check = %+v, want not_run/preview_unavailable", previewCheck)
	}

	foundGate := false
	for _, g := range rep.GatesRun {
		if g == "devmap_preview" {
			foundGate = true
			break
		}
	}
	if !foundGate {
		t.Fatalf("expected devmap_preview in GatesRun, got %v", rep.GatesRun)
	}

	js, err := RenderJSON(rep)
	if err != nil {
		t.Fatalf("RenderJSON: %v", err)
	}
	md := RenderMarkdown(rep)
	sarifBytes, err := RenderSARIF(rep)
	if err != nil {
		t.Fatalf("RenderSARIF: %v", err)
	}
	anns := strings.Join(RenderAnnotations(rep), "\n")
	for _, forbidden := range []string{"RAW_PREVIEWS_STAGE_ERR_SENTINEL", "/private/repo/secret.go"} {
		if strings.Contains(string(js), forbidden) || strings.Contains(md, forbidden) || strings.Contains(string(sarifBytes), forbidden) || strings.Contains(anns, forbidden) {
			t.Fatalf("leaked raw PreviewsErr token %q in rendered output", forbidden)
		}
	}

	// 2. Both per-file Previews and stage-level PreviewsErr: process per-file
	//    entries and still record stage-level preview_unavailable deterministically.
	//    The check failed: one of the entries is a break.
	combined := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		Previews: []PreviewCheckResult{
			{
				Path: "pkg/a.go",
				Report: &devmap.PreviewReport{
					FilePath:        "pkg/a.go",
					ParseStatus:     "Clean",
					DeltaAvailable:  true,
					FileIsIndexed:   true,
					ComparedAgainst: "disk",
					Symbols: []devmap.PreviewSymbol{
						{SymbolName: "RemovedFn", QualifiedName: "pkg/a.go::RemovedFn", Kind: "function", Change: devmap.PreviewChangeRemoved},
					},
				},
			},
		},
		PreviewsErr: rawErr,
	})
	if combined.Summary.BlockingFindings != 1 {
		t.Fatalf("combined blocking findings = %d, want 1", combined.Summary.BlockingFindings)
	}
	if len(combined.Degraded) != 1 || combined.Degraded[0].Code != "preview_unavailable" {
		t.Fatalf("combined degraded = %+v, want preview_unavailable", combined.Degraded)
	}
	for _, c := range combined.Checks {
		if c.Name == "devmap_preview" && (c.Status != verify.CheckStatusFailed || c.Reason != "breaking_change_detected") {
			t.Fatalf("combined devmap_preview check = %+v, want failed/breaking_change_detected", c)
		}
	}

	// 3. Clean empty Previews with nil PreviewsErr remains not_applicable/not_configured.
	clean := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
	})
	if clean.Outcome != OutcomeSuccess || clean.ExitCode != ExitPass {
		t.Fatalf("clean empty previews: got outcome=%q exit=%d, want success/0", clean.Outcome, clean.ExitCode)
	}
	for _, c := range clean.Checks {
		if c.Name == "devmap_preview" && (c.Status != verify.CheckStatusNotApplicable || c.Reason != "not_configured") {
			t.Fatalf("clean devmap_preview check = %+v, want not_applicable/not_configured", c)
		}
	}
}

func TestEvaluateSkippedAndAssertFreeTestsBlockEnforceAndDemoteAdvisory(t *testing.T) {
	file := "pkg/example_test.go"
	lineSkipped := 10
	lineHollow := 20
	rawGaps := []verify.Gap{
		{
			ID:       "GAP-SKIPPED",
			GapType:  "skipped_test",
			Severity: "medium",
			Blocking: true,
			File:     &file,
			Line:     &lineSkipped,
		},
		{
			ID:       "GAP-HOLLOW",
			GapType:  "assert_free_test",
			Severity: "medium",
			Blocking: true,
			File:     &file,
			Line:     &lineHollow,
		},
	}

	makeRange := func(mode string) verify.RangeResult {
		rng := cleanRange()
		demoted := verify.DemoteForMode(rawGaps, mode)
		status, passed := verify.StatusFromGaps(rawGaps, mode)
		rng.Gaps = demoted
		rng.Status = status
		rng.Passed = passed
		return rng
	}

	// In enforce mode, both skipped_test and assert_free_test block PR gating
	// without being classified as hard-safety gaps.
	enforceRep := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        makeRange("enforce"),
		Blast:        cleanBlast(),
	})
	if enforceRep.Outcome != OutcomeFailure || enforceRep.ExitCode != ExitFail {
		t.Fatalf("enforce: got outcome=%q exit=%d, want failure/1", enforceRep.Outcome, enforceRep.ExitCode)
	}
	if enforceRep.Summary.BlockingFindings != 2 || enforceRep.Summary.AdvisoryFindings != 0 || enforceRep.Summary.HardSafety != 0 {
		t.Fatalf("enforce: summary = %+v, want blocking=2 advisory=0 hard_safety=0", enforceRep.Summary)
	}
	for _, f := range enforceRep.Findings {
		if !f.Blocking || f.HardSafety {
			t.Errorf("enforce: finding %+v want Blocking=true HardSafety=false", f)
		}
	}

	// In advisory and warn modes, DemoteForMode demotes both gap types to
	// non-blocking advisory findings so PR gating passes.
	for _, mode := range []string{"advisory", "warn"} {
		rep := Evaluate(EvalInput{
			Mode:         mode,
			BaseSHA:      testBase,
			HeadSHA:      testHead,
			MergeBaseSHA: testBase,
			Range:        makeRange(mode),
			Blast:        cleanBlast(),
		})
		if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
			t.Fatalf("%s: got outcome=%q exit=%d, want success/0", mode, rep.Outcome, rep.ExitCode)
		}
		if rep.Summary.BlockingFindings != 0 || rep.Summary.AdvisoryFindings != 2 || rep.Summary.HardSafety != 0 {
			t.Fatalf("%s: summary = %+v, want blocking=0 advisory=2 hard_safety=0", mode, rep.Summary)
		}
		for _, f := range rep.Findings {
			if f.Blocking || f.HardSafety {
				t.Errorf("%s: finding %+v want Blocking=false HardSafety=false", mode, f)
			}
		}
	}
}
