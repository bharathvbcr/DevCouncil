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

func cleanAttestation() *verify.TestAttestation {
	logSHA, outSHA, errSHA := verify.HashTestLogs("PASS", "")
	return &verify.TestAttestation{
		SchemaVersion: verify.TestAttestationSchemaVersion,
		HeadSHA:       testHead,
		Targets: []verify.TestTargetAttestation{
			{
				Target:       "pkg/a_test.go",
				Status:       verify.TestTargetPassed,
				ExitCode:     0,
				LogSHA256:    logSHA,
				StdoutSHA256: outSHA,
				StderrSHA256: errSHA,
			},
		},
	}
}

func TestQualifyBlastContractTable(t *testing.T) {
	depth, reached := 3, 250

	// 1. Default fail-closed contract (tiered tier, no waiver, no full-suite
	// proof): impact_incomplete, affected_tests_incomplete, outside_every_symbol,
	// and no_post_image_lines are Degraded; only owners_unavailable stays in
	// Notices.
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
	if q.Error || q.Complete || len(q.Degraded) != 4 || len(q.Notices) != 1 {
		t.Fatalf("default incomplete blast: err=%t complete=%t degraded=%+v notices=%+v", q.Error, q.Complete, q.Degraded, q.Notices)
	}
	if q.Notices[0].Code != BlastNoticeOwnersUnavailable {
		t.Fatalf("expected only owners_unavailable in notices, got %+v", q.Notices)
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

	// 1b. With AllowIncompleteBlast=true, the four completeness gaps are downgraded
	// to Notices while owners_unavailable remains a Notice.
	qWaived := QualifyBlastWithOptions(b, nil, testHead, BlastOptions{AllowIncompleteBlast: true})
	if qWaived.Error || qWaived.Complete || len(qWaived.Degraded) != 0 || len(qWaived.Notices) != 5 {
		t.Fatalf("waived incomplete blast: err=%t complete=%t degraded=%+v notices=%+v", qWaived.Error, qWaived.Complete, qWaived.Degraded, qWaived.Notices)
	}
	for _, n := range qWaived.Notices {
		if strings.Contains(n.Message, "PRIVATE_CONST_SYMBOL") {
			t.Fatalf("leaked NearestSymbol in waived notice: %+v", n)
		}
	}

	// 1c. Even with AllowIncompleteBlast=true, real degraded reasons stay Degraded.
	bRealDeg := cleanBlast()
	bRealDeg.Complete = false
	bRealDeg.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	bRealDeg.Unattributed = []devmap.BlastUnattributed{
		{Path: "pkg/const.go", Reason: "outside_every_symbol"},
		{Path: "pkg/unindexed.go", Reason: "file_not_indexed"},
	}
	qRealDeg := QualifyBlastWithOptions(bRealDeg, nil, testHead, BlastOptions{AllowIncompleteBlast: true})
	if qRealDeg.Error || len(qRealDeg.Degraded) != 1 || qRealDeg.Degraded[0].Code != BlastDegFileNotIndexed || len(qRealDeg.Notices) != 1 {
		t.Fatalf("waived blast with file_not_indexed: err=%t degraded=%+v notices=%+v", qRealDeg.Error, qRealDeg.Degraded, qRealDeg.Notices)
	}

	// 1d. Strict unattributed policy keeps outside_every_symbol Degraded even
	// under AllowIncompleteBlast, while keeping owners_unavailable in Notices.
	qStrict := QualifyBlastWithPolicy(b, nil, testHead, BlastPolicy{StrictUnattributed: true})
	if qStrict.Error || len(qStrict.Degraded) != 4 || len(qStrict.Notices) != 1 {
		t.Fatalf("strict unattributed blast: err=%t degraded=%+v notices=%+v", qStrict.Error, qStrict.Degraded, qStrict.Notices)
	}
	if qStrict.CompletenessTier != BlastCompletenessTierStrict {
		t.Fatalf("strict tier = %q, want %q", qStrict.CompletenessTier, BlastCompletenessTierStrict)
	}
	qStrictWaived := QualifyBlastWithOptions(b, nil, testHead, BlastOptions{AllowIncompleteBlast: true, StrictUnattributed: true})
	if qStrictWaived.Error || len(qStrictWaived.Degraded) != 1 || qStrictWaived.Degraded[0].Code != BlastDegOutsideEverySymbol || len(qStrictWaived.Notices) != 4 {
		t.Fatalf("strict unattributed under waiver: err=%t degraded=%+v notices=%+v", qStrictWaived.Error, qStrictWaived.Degraded, qStrictWaived.Notices)
	}

	// 1e. Trusted full-suite fallback matching headSHA converts impact_incomplete,
	// affected_tests_incomplete, outside_every_symbol and no_post_image_lines
	// into audited Notices, each counted in FallbackResolved.
	qFallback := QualifyBlastWithPolicy(b, nil, testHead, BlastPolicy{FullSuiteVerifiedSHA: testHead})
	if qFallback.Error || len(qFallback.Degraded) != 0 || len(qFallback.Notices) != 5 {
		t.Fatalf("fallback blast: err=%t degraded=%+v notices=%+v", qFallback.Error, qFallback.Degraded, qFallback.Notices)
	}
	if !qFallback.FullSuiteVerified || qFallback.FullSuiteFallback != FullSuiteFallbackApplied || qFallback.FallbackResolved != 4 {
		t.Fatalf("fallback metadata: %+v", qFallback)
	}

	// 1f. Unexplained Complete=false -> Degraded (never waived by full-suite fallback).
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
	// Pass -> 0, status success (only when affected tests are attested as passed for HeadSHA).
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: cleanBlast(), Attestation: cleanAttestation(),
	})
	if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass || rep.StatusState != "success" || !rep.ShouldPost {
		t.Fatalf("pass report = %+v", rep)
	}
	if rep.Summary.AffectedTestsCovered != 1 || rep.Summary.AffectedTestsMissing != 0 || rep.Summary.AffectedTestsFailed != 0 {
		t.Fatalf("unexpected affected test summary = %+v", rep.Summary)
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

	// Incomplete blast with any of the four completeness signals fails closed by default.
	incompleteCases := []struct {
		name         string
		unavailable  []devmap.BlastUnavailable
		unattributed []devmap.BlastUnattributed
		wantCode     string
	}{
		{
			name:        "impact_incomplete",
			unavailable: []devmap.BlastUnavailable{{Kind: "impact_incomplete"}},
			wantCode:    BlastNoticeImpactIncomplete,
		},
		{
			name:        "affected_tests_incomplete",
			unavailable: []devmap.BlastUnavailable{{Kind: "affected_tests_incomplete"}},
			wantCode:    BlastNoticeTestsIncomplete,
		},
		{
			name:         "outside_every_symbol",
			unavailable:  []devmap.BlastUnavailable{{Kind: "change_unattributed"}},
			unattributed: []devmap.BlastUnattributed{{Path: "pkg/a.go", Reason: "outside_every_symbol"}},
			wantCode:     BlastNoticeOutsideEverySymbol,
		},
		{
			name:         "no_post_image_lines",
			unavailable:  []devmap.BlastUnavailable{{Kind: "change_unattributed"}},
			unattributed: []devmap.BlastUnattributed{{Path: "pkg/a.go", Reason: "no_post_image_lines"}},
			wantCode:     BlastNoticeNoPostImageLines,
		},
	}
	for _, tc := range incompleteCases {
		t.Run("incomplete_default_"+tc.name, func(t *testing.T) {
			b := cleanBlast()
			b.Complete = false
			b.Unavailable = tc.unavailable
			b.Unattributed = tc.unattributed
			r := Evaluate(EvalInput{
				Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
				Range: cleanRange(), Blast: b,
			})
			if r.Outcome != OutcomeError || r.ExitCode != ExitError || r.StatusState != "error" || r.ErrorCode != "degraded" {
				t.Fatalf("%s default report = %+v", tc.name, r)
			}
			if len(r.Degraded) != 1 || r.Degraded[0].Code != tc.wantCode {
				t.Fatalf("%s degraded = %+v, want code %s", tc.name, r.Degraded, tc.wantCode)
			}
		})
	}

	// Incomplete blast with no stated cause fails closed as the non-waivable
	// degraded item blast_incomplete_unexplained (PR #335), with or without
	// the AllowIncompleteBlast waiver.
	bIncompleteNoItems := cleanBlast()
	bIncompleteNoItems.Complete = false
	for _, waive := range []bool{false, true} {
		repIncompleteNoItems := Evaluate(EvalInput{
			Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
			Range: cleanRange(), Blast: bIncompleteNoItems, Attestation: cleanAttestation(), AllowIncompleteBlast: waive,
		})
		if repIncompleteNoItems.Outcome != OutcomeError || repIncompleteNoItems.ExitCode != ExitError || repIncompleteNoItems.StatusState != "error" || repIncompleteNoItems.ErrorCode != "degraded" {
			t.Fatalf("incomplete blast with no stated cause (waive=%t) yielded %+v", waive, repIncompleteNoItems)
		}
		if len(repIncompleteNoItems.Degraded) != 1 || repIncompleteNoItems.Degraded[0].Code != BlastDegIncompleteUnexplained {
			t.Fatalf("incomplete blast with no stated cause (waive=%t) degraded = %+v", waive, repIncompleteNoItems.Degraded)
		}
	}

	// owners_unavailable alone with blast.Complete == true still passes (exit 0).
	bOwnersOnly := cleanBlast()
	bOwnersOnly.Complete = true
	bOwnersOnly.Unavailable = []devmap.BlastUnavailable{{Kind: "owners_unavailable"}}
	repOwnersOnly := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bOwnersOnly, Attestation: cleanAttestation(),
	})
	if repOwnersOnly.Outcome != OutcomeSuccess || repOwnersOnly.ExitCode != ExitPass || repOwnersOnly.StatusState != "success" {
		t.Fatalf("owners_unavailable with complete blast yielded %+v", repOwnersOnly)
	}
	if len(repOwnersOnly.Notices) != 1 || repOwnersOnly.Notices[0].Code != BlastNoticeOwnersUnavailable {
		t.Fatalf("owners_unavailable notices = %+v", repOwnersOnly.Notices)
	}

	// Explicit AllowIncompleteBlast waiver downgrades the four completeness signals to Notices,
	// records the waiver in Report, returns OutcomeSuccess, and surfaces completeness + notices in Markdown and SARIF.
	bWaived := cleanBlast()
	bWaived.Complete = false
	bWaived.Unavailable = []devmap.BlastUnavailable{
		{Kind: "impact_incomplete"},
		{Kind: "affected_tests_incomplete"},
		{Kind: "change_unattributed"},
	}
	bWaived.Unattributed = []devmap.BlastUnattributed{
		{Path: "pkg/a.go", Reason: "outside_every_symbol"},
		{Path: "pkg/deleted.go", Reason: "no_post_image_lines"},
	}
	repWaived := Evaluate(EvalInput{
		Mode: "enforce", AllowIncompleteBlast: true, BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bWaived, Attestation: cleanAttestation(),
	})
	if repWaived.Outcome != OutcomeSuccess || repWaived.ExitCode != ExitPass || repWaived.StatusState != "success" {
		t.Fatalf("waived incomplete blast report = %+v", repWaived)
	}
	if !repWaived.AllowIncompleteBlast || len(repWaived.Degraded) != 0 || len(repWaived.Notices) != 4 || repWaived.Summary.Notices != 4 {
		t.Fatalf("waived incomplete blast fields: allow=%t degraded=%+v notices=%+v summary=%+v",
			repWaived.AllowIncompleteBlast, repWaived.Degraded, repWaived.Notices, repWaived.Summary)
	}
	mdWaived := RenderMarkdown(repWaived)
	for _, want := range []string{
		"| Notices | 4 |",
		"| Blast complete | no |",
		"--allow-incomplete-blast",
		"`blast_impact_incomplete`",
		"`blast_affected_tests_incomplete`",
		"`blast_outside_every_symbol`",
		"`blast_no_post_image_lines`",
	} {
		if !strings.Contains(mdWaived, want) {
			t.Errorf("waived Markdown missing %q:\n%s", want, mdWaived)
		}
	}
	sarifWaivedBytes, err := RenderSARIF(repWaived)
	if err != nil {
		t.Fatalf("RenderSARIF(waived): %v", err)
	}
	var sarifWaived struct {
		Runs []struct {
			Results []struct {
				RuleID string `json:"ruleId"`
				Level  string `json:"level"`
			} `json:"results"`
		} `json:"runs"`
	}
	if err := json.Unmarshal(sarifWaivedBytes, &sarifWaived); err != nil {
		t.Fatalf("unmarshal waived SARIF: %v", err)
	}
	if len(sarifWaived.Runs) != 1 {
		t.Fatalf("expected 1 SARIF run, got %d", len(sarifWaived.Runs))
	}
	noteRules := map[string]bool{}
	for _, res := range sarifWaived.Runs[0].Results {
		if res.Level != "note" {
			t.Errorf("expected note level for waived notice result %+v", res)
		}
		noteRules[res.RuleID] = true
	}
	for _, wantRule := range []string{
		"notice/blast_incomplete_waiver",
		"notice/blast_impact_incomplete",
		"notice/blast_affected_tests_incomplete",
		"notice/blast_outside_every_symbol",
		"notice/blast_no_post_image_lines",
	} {
		if !noteRules[wantRule] {
			t.Errorf("waived SARIF missing note rule %q; got %+v", wantRule, noteRules)
		}
	}

	// AllowIncompleteBlast must NOT bypass real degraded checks like file_not_indexed.
	bWaivedRealDeg := cleanBlast()
	bWaivedRealDeg.Complete = false
	bWaivedRealDeg.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	bWaivedRealDeg.Unattributed = []devmap.BlastUnattributed{{Path: "pkg/a.go", Reason: "file_not_indexed"}}
	repWaivedRealDeg := Evaluate(EvalInput{
		Mode: "enforce", AllowIncompleteBlast: true, BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bWaivedRealDeg,
	})
	if repWaivedRealDeg.Outcome != OutcomeError || repWaivedRealDeg.ExitCode != ExitError || repWaivedRealDeg.ErrorCode != "degraded" {
		t.Fatalf("waived blast with file_not_indexed yielded %+v", repWaivedRealDeg)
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

func TestEvaluateTestAttestationMatrixAndMarkdownPrivacy(t *testing.T) {
	logSHA, _, _ := verify.HashTestLogs("RAW_TEST_LOG_SENTINEL", "RAW_STDERR_SENTINEL")

	// 1. Missing attestation when AffectedTests is non-empty -> OutcomeError (exit 2).
	repMissing := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: cleanBlast(),
	})
	if repMissing.Outcome != OutcomeError || repMissing.ExitCode != ExitError || repMissing.ErrorCode != "attestation_missing" {
		t.Fatalf("missing attestation = %+v", repMissing)
	}
	if repMissing.Summary.AffectedTestsCovered != 0 || repMissing.Summary.AffectedTestsMissing != 1 {
		t.Fatalf("missing summary = %+v", repMissing.Summary)
	}
	mdMissing := RenderMarkdown(repMissing)
	if !strings.Contains(mdMissing, "| Affected tests covered (attested) | 0 |") ||
		!strings.Contains(mdMissing, "| Affected tests missing (attested) | 1 |") {
		t.Errorf("markdown missing covered/missing counts:\n%s", mdMissing)
	}

	// 2. Malformed / unreadable attestation -> OutcomeError (exit 2), never leaks raw error text.
	repInvalid := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: cleanBlast(),
		AttestationErr: errors.New("ATTEST_PARSE_ERROR_SENTINEL: unexpected token"),
	})
	if repInvalid.Outcome != OutcomeError || repInvalid.ExitCode != ExitError || repInvalid.ErrorCode != "attestation_invalid" {
		t.Fatalf("invalid attestation = %+v", repInvalid)
	}
	if strings.Contains(RenderMarkdown(repInvalid), "ATTEST_PARSE_ERROR_SENTINEL") {
		t.Fatal("Markdown leaked raw attestation parse error")
	}

	// 3. Stale attestation (different HeadSHA) -> OutcomeError (exit 2).
	staleAtt := cleanAttestation()
	staleAtt.HeadSHA = strings.Repeat("9", 40)
	repStale := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: cleanBlast(), Attestation: staleAtt,
	})
	if repStale.Outcome != OutcomeError || repStale.ExitCode != ExitError || repStale.ErrorCode != "attestation_head_mismatch" {
		t.Fatalf("stale attestation = %+v", repStale)
	}

	// 4. Attestation omits an affected test -> OutcomeError (exit 2).
	bTwo := cleanBlast()
	bTwo.Tests = []devmap.BlastTest{
		{Distance: 1, Path: "pkg/a_test.go"},
		{Distance: 1, Path: "pkg/b_test.go"},
	}
	repOmitted := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bTwo, Attestation: cleanAttestation(),
	})
	if repOmitted.Outcome != OutcomeError || repOmitted.ExitCode != ExitError || repOmitted.ErrorCode != "attestation_affected_tests_missing" {
		t.Fatalf("omitted affected test = %+v", repOmitted)
	}
	if repOmitted.Summary.AffectedTestsCovered != 1 || repOmitted.Summary.AffectedTestsMissing != 1 {
		t.Fatalf("omitted summary = %+v", repOmitted.Summary)
	}

	// 5. Failing affected test -> OutcomeFailure (exit 1), fixed vocabulary only.
	failAtt := &verify.TestAttestation{
		SchemaVersion: verify.TestAttestationSchemaVersion,
		HeadSHA:       testHead,
		Targets: []verify.TestTargetAttestation{
			{Target: "pkg/a_test.go", Status: verify.TestTargetFailed, Command: "RAW_CMD_SENTINEL", ExitCode: 1, LogSHA256: logSHA},
		},
	}
	repFailed := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: cleanBlast(), Attestation: failAtt,
	})
	if repFailed.Outcome != OutcomeFailure || repFailed.ExitCode != ExitFail || repFailed.StatusState != "failure" {
		t.Fatalf("failed affected test = %+v", repFailed)
	}
	if repFailed.Summary.AffectedTestsCovered != 1 || repFailed.Summary.AffectedTestsFailed != 1 || repFailed.Summary.AffectedTestsMissing != 0 {
		t.Fatalf("failed summary = %+v", repFailed.Summary)
	}
	mdFailed := RenderMarkdown(repFailed)
	for _, sentinel := range []string{"RAW_TEST_LOG_SENTINEL", "RAW_STDERR_SENTINEL", "RAW_CMD_SENTINEL"} {
		if strings.Contains(mdFailed, sentinel) {
			t.Errorf("Markdown leaked %q:\n%s", sentinel, mdFailed)
		}
	}
	if !strings.Contains(mdFailed, "Affected test failed in test attestation.") {
		t.Errorf("Markdown missing fixed vocabulary message for failed affected test:\n%s", mdFailed)
	}

	// 6. Empty AffectedTests with no attestation -> OutcomeSuccess (exit 0).
	bNoTests := cleanBlast()
	bNoTests.Tests = []devmap.BlastTest{}
	repNoTests := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bNoTests,
	})
	if repNoTests.Outcome != OutcomeSuccess || repNoTests.ExitCode != ExitPass {
		t.Fatalf("no affected tests without attestation = %+v", repNoTests)
	}
}

// richBlastAttestation is a passing test attestation for richBlast's affected
// tests: since #286 enforce mode needs one whenever blast names affected tests.
func richBlastAttestation() *verify.TestAttestation {
	att := cleanAttestation()
	passed := att.Targets[0]
	att.Targets = nil
	for _, target := range []string{"pkg/a/core_test.go", "pkg/b/service_test.go"} {
		entry := passed
		entry.Target = target
		att.Targets = append(att.Targets, entry)
	}
	return att
}

func richBlast() *devmap.Blast {
	depth, reached := 3, 250
	return &devmap.Blast{
		Change:       testBase + ".." + testHead,
		Complete:     false,
		ChangedFiles: []devmap.BlastChangedFile{{Path: "pkg/a/core.go", Status: "modified"}},
		Seeds: []devmap.BlastSeed{
			{FilePath: "pkg/a/core.go", QualifiedName: "pkg/a/core.go::Compute", StartLine: 10, EndLine: 24, ChangedLines: 6, DeletionOnly: false},
			{FilePath: "pkg/a/core.go", QualifiedName: "pkg/a/core.go::RemovedHelper", StartLine: 30, EndLine: 32, ChangedLines: 1, DeletionOnly: true},
		},
		Impacted: []devmap.BlastImpact{
			{Distance: 2, FilePath: "pkg/c/api.go", QualifiedName: "pkg/c/api.go::Endpoint"},
			{Distance: 1, FilePath: "pkg/b/service.go", QualifiedName: "pkg/b/service.go::Handle"},
		},
		Files: []devmap.BlastFile{
			{Path: "pkg/b/service.go", Symbols: 3, NearestDistance: 1, Changed: false},
			{Path: "pkg/a/core.go", Symbols: 2, NearestDistance: 0, Changed: true},
		},
		Modules: []devmap.BlastModule{
			{Path: "pkg/b", Files: 1, Symbols: 3, NearestDistance: 1, Changed: false, TestSignal: "stale"},
			{Path: "pkg/a", Files: 1, Symbols: 2, NearestDistance: 0, Changed: true, TestSignal: "changed"},
			{Path: ".", Files: 1, Symbols: 1, NearestDistance: 2, Changed: false, TestSignal: "none"},
		},
		Tests: []devmap.BlastTest{
			{Distance: 2, Path: "pkg/b/service_test.go"},
			{Distance: 1, Path: "pkg/a/core_test.go"},
		},
		Owners: []devmap.BlastOwner{
			{Name: "Alice Private", Email: "alice.private@corp.example"},
			{Name: "Bob Private", Email: "bob.private@corp.example"},
		},
		Unattributed: []devmap.BlastUnattributed{},
		Unavailable: []devmap.BlastUnavailable{
			{Kind: "impact_incomplete", Depth: &depth, Reached: &reached},
		},
	}
}

func TestTieredBlastSummaryPathsModeDefault(t *testing.T) {
	rng := cleanRange()
	rng.ChangedFiles = []string{"pkg/a/core.go"}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: richBlast(), Attestation: richBlastAttestation(),
		// richBlast reports impact_incomplete. Since #334 an incomplete blast
		// fails closed unless the waiver is set, and under the waiver the gap
		// is the blast_impact_incomplete notice this test renders.
		AllowIncompleteBlast: true,
	})
	if rep.Outcome != OutcomeSuccess {
		t.Fatalf("outcome = %q, want success (%+v)", rep.Outcome, rep)
	}
	if rep.Blast.Detail != BlastDetailPaths {
		t.Fatalf("blast detail = %q, want paths", rep.Blast.Detail)
	}
	if len(rep.Blast.Seeds) != 0 || len(rep.Blast.ImpactedSymbols) != 0 {
		t.Fatalf("paths mode must not populate symbols: seeds=%+v impacted=%+v", rep.Blast.Seeds, rep.Blast.ImpactedSymbols)
	}
	if rep.Blast.OwnerCount != 2 {
		t.Fatalf("owner_count = %d, want 2", rep.Blast.OwnerCount)
	}
	// Verify deterministic sorting by nearest_distance then path.
	if len(rep.Blast.ImpactedModules) != 3 ||
		rep.Blast.ImpactedModules[0].Path != "pkg/a" || rep.Blast.ImpactedModules[0].TestSignal != "changed" ||
		rep.Blast.ImpactedModules[1].Path != "pkg/b" || rep.Blast.ImpactedModules[1].TestSignal != "stale" ||
		rep.Blast.ImpactedModules[2].Path != "." || rep.Blast.ImpactedModules[2].TestSignal != "none" {
		t.Fatalf("unexpected modules ordering: %+v", rep.Blast.ImpactedModules)
	}
	if len(rep.Blast.ImpactedFiles) != 2 || rep.Blast.ImpactedFiles[0].Path != "pkg/a/core.go" || rep.Blast.ImpactedFiles[1].Path != "pkg/b/service.go" {
		t.Fatalf("unexpected files ordering: %+v", rep.Blast.ImpactedFiles)
	}
	if len(rep.Blast.AffectedTestDetails) != 2 || rep.Blast.AffectedTestDetails[0].Path != "pkg/a/core_test.go" || rep.Blast.AffectedTestDetails[0].Distance != 1 {
		t.Fatalf("unexpected test details: %+v", rep.Blast.AffectedTestDetails)
	}

	out, err := RenderScrubbed(context.Background(), rep, nil)
	if err != nil {
		t.Fatalf("RenderScrubbed error: %v", err)
	}
	// Markdown must render blast summary counts, module test_signal, files, test paths, and impact_incomplete notice.
	for _, want := range []string{
		"#### Blast Radius Summary",
		"**Changed seeds:** 2 | **Impacted symbols:** 2 | **Affected tests:** 2",
		"`blast_impact_incomplete`",
		"| `pkg/a` | 1 | 2 | 0 | yes | `changed` |",
		"| `pkg/b` | 1 | 3 | 1 | no | `stale` |",
		"| `.` | 1 | 1 | 2 | no | `none` |",
		"| `pkg/a/core.go` | 2 | 0 | yes |",
		"| `pkg/a/core_test.go` | 1 |",
	} {
		if !strings.Contains(out.Markdown, want) {
			t.Errorf("Markdown missing %q:\n%s", want, out.Markdown)
		}
	}
	// Paths mode must NEVER emit symbol names or owner emails/names on any surface.
	for _, forbidden := range []string{
		"Compute",
		"RemovedHelper",
		"Handle",
		"Endpoint",
		"alice.private@corp.example",
		"bob.private@corp.example",
		"Alice Private",
		"Bob Private",
	} {
		if strings.Contains(out.Markdown, forbidden) {
			t.Errorf("Markdown leaked %q in paths mode:\n%s", forbidden, out.Markdown)
		}
		if strings.Contains(string(out.JSON), forbidden) {
			t.Errorf("JSON leaked %q in paths mode:\n%s", forbidden, out.JSON)
		}
		if strings.Contains(string(out.SARIF), forbidden) {
			t.Errorf("SARIF leaked %q in paths mode:\n%s", forbidden, out.SARIF)
		}
		if strings.Contains(strings.Join(out.Annotations, "\n"), forbidden) {
			t.Errorf("Annotations leaked %q in paths mode", forbidden)
		}
	}
}

func TestTieredBlastSummarySymbolsModeOptInAndEscaping(t *testing.T) {
	b := richBlast()
	b.Seeds = append(b.Seeds, devmap.BlastSeed{
		FilePath:      "pkg/a/core.go",
		QualifiedName: "pkg/a/core.go::@victim`<script>`|::error::pwn\nline2",
		StartLine:     40,
		EndLine:       40,
		ChangedLines:  9,
		DeletionOnly:  false,
	})
	rng := cleanRange()
	rng.ChangedFiles = []string{"pkg/a/core.go"}

	rep := Evaluate(EvalInput{
		Mode: "enforce", BlastDetail: BlastDetailSymbols,
		BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b, Attestation: richBlastAttestation(),
		// See TestTieredBlastSummaryPathsModeDefault: the waiver keeps #334's
		// fail-closed default and lets impact_incomplete render as a notice.
		AllowIncompleteBlast: true,
	})
	if rep.Outcome != OutcomeSuccess {
		t.Fatalf("outcome = %q, want success", rep.Outcome)
	}
	if rep.Blast.Detail != BlastDetailSymbols || len(rep.Blast.Seeds) != 3 || len(rep.Blast.ImpactedSymbols) != 2 {
		t.Fatalf("unexpected symbols blast: %+v", rep.Blast)
	}
	// Seeds sorted by ChangedLines desc: 9, 6, 1.
	if rep.Blast.Seeds[0].ChangedLines != 9 || rep.Blast.Seeds[1].ChangedLines != 6 || !rep.Blast.Seeds[2].DeletionOnly {
		t.Fatalf("unexpected seed ordering: %+v", rep.Blast.Seeds)
	}
	// Impacted symbols sorted by Distance asc: 1, 2.
	if rep.Blast.ImpactedSymbols[0].Distance != 1 || rep.Blast.ImpactedSymbols[1].Distance != 2 {
		t.Fatalf("unexpected impacted symbols ordering: %+v", rep.Blast.ImpactedSymbols)
	}

	out, err := RenderScrubbed(context.Background(), rep, nil)
	if err != nil {
		t.Fatalf("RenderScrubbed error: %v", err)
	}
	for _, want := range []string{
		"##### Changed Seed Symbols",
		"##### Impacted Symbols",
		"`pkg/a/core.go\\x3a\\x3aCompute`",
		"`pkg/a/core.go\\x3a\\x3aRemovedHelper`",
		"| yes |",
		"`pkg/b/service.go\\x3a\\x3aHandle`",
		"`pkg/a/core.go\\x3a\\x3a@victim\\x60\\x3cscript\\x3e\\x60\\|\\x3a\\x3aerror\\x3a\\x3apwn\\x0aline2`",
	} {
		if !strings.Contains(out.Markdown, want) {
			t.Errorf("Markdown missing %q:\n%s", want, out.Markdown)
		}
	}
	for _, forbidden := range []string{"<script>", "::error::pwn", "alice.private@corp.example", "bob.private@corp.example"} {
		if strings.Contains(out.Markdown, forbidden) {
			t.Errorf("Markdown leaked unescaped/forbidden %q:\n%s", forbidden, out.Markdown)
		}
	}
}

func TestBlastWithholdsSecretPathsAndCapsLargePayloads(t *testing.T) {
	b := &devmap.Blast{
		Change:       testBase + ".." + testHead,
		Complete:     true,
		ChangedFiles: []devmap.BlastChangedFile{{Path: ".env.production", Status: "modified"}},
		Seeds: []devmap.BlastSeed{
			{FilePath: ".env.production", QualifiedName: ".env.production::SECRET_KEY", StartLine: 1, EndLine: 2, ChangedLines: 1},
		},
		Impacted: []devmap.BlastImpact{
			{Distance: 1, FilePath: "secrets/prod.pem", QualifiedName: "secrets/prod.pem::CERT"},
		},
		Files: []devmap.BlastFile{
			{Path: ".env.production", Symbols: 1, NearestDistance: 0, Changed: true},
		},
		Modules: []devmap.BlastModule{
			{Path: "secrets/prod.key", Files: 1, Symbols: 1, NearestDistance: 1, Changed: false, TestSignal: "none"},
		},
		Tests: []devmap.BlastTest{
			{Distance: 1, Path: ".env.test"},
		},
		Owners:       []devmap.BlastOwner{{Name: "Sec", Email: "sec@corp.example"}},
		Unattributed: []devmap.BlastUnattributed{},
		Unavailable:  []devmap.BlastUnavailable{},
	}
	rng := cleanRange()
	rng.ChangedFiles = []string{".env.production"}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BlastDetail: BlastDetailSymbols,
		BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b,
	})
	out, err := RenderScrubbed(context.Background(), rep, nil)
	if err != nil {
		t.Fatalf("RenderScrubbed error: %v", err)
	}
	for _, secret := range []string{".env.production", "secrets/prod.pem", "secrets/prod.key", ".env.test", "SECRET_KEY", "CERT", "sec@corp.example"} {
		if strings.Contains(out.Markdown, secret) || strings.Contains(string(out.JSON), secret) {
			t.Errorf("leaked secret path/symbol/email %q\nMD:\n%s\nJSON:\n%s", secret, out.Markdown, out.JSON)
		}
	}

	// Large payload caps and determinism check.
	big := cleanBlast()
	for i := 0; i < 60; i++ {
		big.Modules = append(big.Modules, devmap.BlastModule{
			Path: fmt.Sprintf("pkg/mod_%03d", i), Files: 2, Symbols: 5, NearestDistance: i % 3, TestSignal: "stale",
		})
		big.Files = append(big.Files, devmap.BlastFile{
			Path: fmt.Sprintf("pkg/mod_%03d/file_%03d.go", i, i), Symbols: 5, NearestDistance: i % 3,
		})
		big.Tests = append(big.Tests, devmap.BlastTest{
			Path: fmt.Sprintf("pkg/mod_%03d/file_%03d_test.go", i, i), Distance: i % 3,
		})
		big.Seeds = append(big.Seeds, devmap.BlastSeed{
			FilePath: "pkg/a.go", QualifiedName: fmt.Sprintf("pkg/a.go::Seed%03d", i), StartLine: i + 1, EndLine: i + 2, ChangedLines: 1,
		})
		big.Impacted = append(big.Impacted, devmap.BlastImpact{
			FilePath: "pkg/b.go", QualifiedName: fmt.Sprintf("pkg/b.go::Caller%03d", i), Distance: 1,
		})
	}
	in := EvalInput{
		Mode: "enforce", BlastDetail: BlastDetailSymbols,
		BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: big,
	}
	r1 := Evaluate(in)
	r2 := Evaluate(in)
	if len(r1.Blast.ImpactedModules) != MaxBlastModules || len(r1.Blast.ImpactedFiles) != MaxBlastFiles ||
		len(r1.Blast.AffectedTestDetails) != MaxBlastTests || len(r1.Blast.Seeds) != MaxBlastSymbols ||
		len(r1.Blast.ImpactedSymbols) != MaxBlastSymbols {
		t.Fatalf("caps not enforced: mods=%d files=%d tests=%d seeds=%d syms=%d",
			len(r1.Blast.ImpactedModules), len(r1.Blast.ImpactedFiles), len(r1.Blast.AffectedTestDetails),
			len(r1.Blast.Seeds), len(r1.Blast.ImpactedSymbols))
	}
	m1, m2 := RenderMarkdown(r1), RenderMarkdown(r2)
	if m1 != m2 {
		t.Fatal("RenderMarkdown with large blast is not deterministic")
	}
	if len(m1) >= 65536 {
		t.Fatalf("Markdown length %d >= 65536", len(m1))
	}

	// Invalid BlastDetail must fail closed.
	badRep := Evaluate(EvalInput{Mode: "enforce", BlastDetail: "invalid_tier", BaseSHA: testBase, HeadSHA: testHead})
	if badRep.Outcome != OutcomeError || badRep.ExitCode != ExitError || badRep.ErrorCode != "invalid_blast_detail" {
		t.Fatalf("invalid blast detail yielded %+v", badRep)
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
				Attestation: cleanAttestation(),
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

	// 2. outside_every_symbol only is a fail-closed blast completeness gap by
	// default (PR #334): OutcomeError (exit 2) without the trusted waiver.
	bOutside := cleanBlast()
	bOutside.Complete = false
	bOutside.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	bOutside.Unattributed = []devmap.BlastUnattributed{{
		Path: "pkg/a.go", Reason: "outside_every_symbol", NearestSymbol: "DO_NOT_LEAK_SYMBOL",
	}}
	repOutsideDefault := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bOutside, Attestation: cleanAttestation(),
	})
	if repOutsideDefault.Outcome != OutcomeError || repOutsideDefault.ExitCode != ExitError ||
		repOutsideDefault.Summary.Degraded != 1 || repOutsideDefault.Degraded[0].Code != BlastDegOutsideEverySymbol {
		t.Fatalf("outside_every_symbol default tier must fail closed: got %+v", repOutsideDefault)
	}

	// Under the trusted --allow-incomplete-blast waiver it passes (exit 0)
	// with a visible Markdown notice row, workflow annotation, and SARIF note entry.
	repOutside := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: cleanRange(), Blast: bOutside, Attestation: cleanAttestation(), AllowIncompleteBlast: true,
	})
	if repOutside.Outcome != OutcomeSuccess || repOutside.ExitCode != ExitPass || repOutside.StatusState != "success" {
		t.Fatalf("outside_every_symbol waived: got %+v", repOutside)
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
	// Two note-level results: the incomplete-blast waiver and the notice.
	if len(sarifDoc.Runs) != 1 || len(sarifDoc.Runs[0].Results) != 2 {
		t.Fatalf("expected 2 SARIF note results, got %s", sarifOutsideBytes)
	}
	res := sarifDoc.Runs[0].Results[0]
	for _, r := range sarifDoc.Runs[0].Results {
		if r.RuleID == "notice/blast_outside_every_symbol" {
			res = r
		}
	}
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
