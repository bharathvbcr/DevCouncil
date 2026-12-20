package verify_test

// The host's half of the rigor wiring, driven against the real dcverify.
//
// dc/dcverify proves the boundary refuses a verifier that misbehaves. What is
// left to prove is the thing TASK-P7-1 was opened for: that this host actually
// spawns it, that the findings become gaps the repair loop can route, and —
// above all — that a report never claims a gate it did not run.
//
// Every assertion below is about that last property in one form or another,
// because it is the one whose failure mode is silent. A missing gap is visible
// the first time someone looks for it; a `rigor_applied: []` that means "no
// verifier ran" while reading as "the gates found nothing" is not.

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// plantedDiff carries one blocking case for each findings gate. The AWS key is
// the example key AWS publishes for this purpose; `todo!()` is one of the empty
// bodies the stub detector treats as blocking rather than advisory.
const plantedDiff = `diff --git a/src/handler.rs b/src/handler.rs
--- a/src/handler.rs
+++ b/src/handler.rs
@@ -1,0 +1,4 @@
+pub fn handle() -> Result<(), Error> {
+    let aws_key = "AKIAIOSFODNN7EXAMPLE";
+    todo!()
+}
`

// plantedTask is the task that diff belongs to, planned so the file is in
// scope: an orphan-diff gap would pass through the same gap list and make the
// assertions below ambiguous about which check produced what.
func plantedTask(id string) *store.Task {
	return &store.Task{
		ID:         id,
		Difficulty: "easy",
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/handler.rs", AllowedChange: dc.ChangeModify},
		},
	}
}

// withRigor builds the Input for a run whose gates really execute.
func withRigor(t *testing.T, id, gateMode string) verify.Input {
	t.Helper()
	return verify.Input{
		Task:         plantedTask(id),
		GateMode:     gateMode,
		ChangedFiles: []string{"src/handler.rs"},
		DiffContent:  plantedDiff,
		DiffEmpty:    false,
		WorkPresent:  true,
		Rigor:        dcverify.New(testsupport.DCVerify(t), t.TempDir()),
	}
}

func gapsByType(gaps []verify.Gap) map[string][]verify.Gap {
	out := map[string][]verify.Gap{}
	for _, g := range gaps {
		out[g.GapType] = append(out[g.GapType], g)
	}
	return out
}

// TestTheRigorGatesActuallyRun is TASK-P7-1's acceptance in one test.
//
// Before this wiring the host recorded `rigor_applied: []` for every run while
// documenting stub, secret and coverage gates, so a diff carrying a live
// credential verified clean.
func TestTheRigorGatesActuallyRun(t *testing.T) {
	gaps, meta := verify.Run(context.Background(), withRigor(t, "TASK-RIGOR", "enforce"))
	result := verify.ToMCP("TASK-RIGOR", gaps, meta)

	if len(result.RigorApplied) == 0 {
		t.Fatalf("rigor_applied is empty for a run whose gates were configured and ran: %+v", result)
	}
	for _, gate := range []string{dcverify.GateSecretScan, dcverify.GateStubDetection} {
		if !slicesContains(result.RigorApplied, gate) {
			t.Errorf("rigor_applied=%v omits %s", result.RigorApplied, gate)
		}
	}
	// Coverage did not run — no profile was supplied — so it must not appear in
	// the list of gates that did.
	if slicesContains(result.RigorApplied, dcverify.GateDiffCoverage) {
		t.Errorf("rigor_applied=%v names the coverage gate for a run with no profile",
			result.RigorApplied)
	}
	if result.CoverageMeasured {
		t.Error("coverage_measured is true for a run with no coverage profile")
	}
	if result.CoverageSkippedReason == "" {
		t.Error("unmeasured coverage needs a reason")
	}
	// Gates ran, so there is nothing to explain away.
	if result.RigorSkippedReason != "" {
		t.Errorf("rigor_skipped_reason=%q for a run whose gates ran", result.RigorSkippedReason)
	}

	byType := gapsByType(gaps)
	secrets := byType["security_risk"]
	if len(secrets) != 1 {
		t.Fatalf("security_risk gaps=%+v, want the planted credential", secrets)
	}
	if !secrets[0].Blocking || secrets[0].Severity != "critical" {
		t.Errorf("a credential in the diff must be a critical blocking gap: %+v", secrets[0])
	}
	if secrets[0].File == nil || *secrets[0].File != "src/handler.rs" {
		t.Errorf("the gap must name the file: %+v", secrets[0])
	}
	if secrets[0].Line == nil || *secrets[0].Line != 2 {
		t.Errorf("the gap must name the line the credential is on: %+v", secrets[0].Line)
	}
	// The gap travels into the store, the terminal and the session log. A
	// report that quotes the key has copied the credential into all three.
	for _, e := range secrets[0].Evidence {
		if strings.Contains(e, "AKIAIOSFODNN7EXAMPLE") {
			t.Errorf("the gap quotes the credential in full: %q", e)
		}
	}

	stubs := byType["stub_detected"]
	if len(stubs) != 1 {
		t.Fatalf("stub_detected gaps=%+v, want the planted empty body", stubs)
	}
	if !stubs[0].Blocking {
		t.Errorf("an empty body is a blocking stub: %+v", stubs[0])
	}

	// And the whole point: the task must not verify.
	if result.Passed || result.Status != "blocked" {
		t.Fatalf("a diff carrying a credential and a stub must not pass: status=%s passed=%v",
			result.Status, result.Passed)
	}
}

// TestRigorFindingsRouteToRepairActions. A gap the repair loop cannot categorise
// falls through to "review", which tells an agent nothing about what to do.
func TestRigorFindingsRouteToRepairActions(t *testing.T) {
	gaps, meta := verify.Run(context.Background(), withRigor(t, "TASK-ROUTE", "enforce"))
	result := verify.ToMCP("TASK-ROUTE", gaps, meta)

	want := map[string]string{"security_risk": "security", "stub_detected": "fix_code"}
	seen := map[string]string{}
	for _, a := range append(result.NextActions, result.AdvisoryActions...) {
		if _, interesting := want[a.GapType]; interesting {
			seen[a.GapType] = a.Category
			if strings.TrimSpace(a.Action) == "" {
				t.Errorf("%s carries no action text", a.GapType)
			}
		}
	}
	for gapType, category := range want {
		if seen[gapType] != category {
			t.Errorf("%s routed to category %q, want %q", gapType, seen[gapType], category)
		}
	}
}

// The AST checks' gates reach the gap vocabulary: an unwaived allow-stub is
// reclassified as a blocking stub_detected gap routed to fix_code, a validly
// waived allow-stub becomes a non-blocking stub_declared gap routed to review,
// and the two test-rigor checks become blocking gaps in enforce mode routed to
// NextActions under add_test.
func TestStubFamilyGatesBecomeTheirGaps(t *testing.T) {
	in := withRigor(t, "TASK-AST", "enforce")
	in.Task.PlannedFiles = []dc.PlannedFile{{Path: "src/t.rs", AllowedChange: dc.ChangeCreate}}
	in.ChangedFiles = []string{"src/t.rs"}
	in.DiffContent = `diff --git a/src/t.rs b/src/t.rs
new file mode 100644
--- /dev/null
+++ b/src/t.rs
@@ -0,0 +1,8 @@
+// allow-stub: the parser lands in the next task
+pub fn parse() { todo!() }
+#[test]
+#[ignore]
+fn later() { assert!(true); }
+#[test]
+fn hollow() { let _ = parse; }
+
`
	gaps, meta := verify.Run(context.Background(), in)
	byType := gapsByType(gaps)
	detected := byType["stub_detected"]
	if len(detected) != 1 || !detected[0].Blocking || detected[0].Severity != "high" ||
		!strings.Contains(detected[0].Description, "the parser lands in the next task") {
		t.Errorf("stub_detected = %+v, want one blocking high-severity gap without signed waiver", detected)
	}
	if n := len(byType["stub_declared"]); n != 0 {
		t.Errorf("an unwaived allow-stub still produced %d stub_declared gaps", n)
	}
	result := verify.ToMCP("TASK-AST", gaps, meta)
	nextRouted := map[string]string{}
	for _, a := range result.NextActions {
		nextRouted[a.GapType] = a.Category
	}
	for gapType, category := range map[string]string{
		"skipped_test": "add_test", "assert_free_test": "add_test",
	} {
		if len(byType[gapType]) != 1 || !byType[gapType][0].Blocking {
			t.Errorf("%s gaps = %+v, want exactly one blocking", gapType, byType[gapType])
		}
		if nextRouted[gapType] != category {
			t.Errorf("%s routed in NextActions to %q, want %q", gapType, nextRouted[gapType], category)
		}
	}
	if nextRouted["stub_detected"] != "fix_code" {
		t.Errorf("stub_detected routed in NextActions to %q, want %q", nextRouted["stub_detected"], "fix_code")
	}

	// With a valid out-of-band signed waiver, the same allow-stub emits a
	// non-blocking stub_declared gap routed to review.
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
		t.Fatal(err)
	}
	signersJSON, err := json.Marshal(map[string]any{
		"signers": []map[string]string{
			{"key_id": "lead-1", "public_key": base64.StdEncoding.EncodeToString(pub)},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(dc.ReviewSignersRel)), signersJSON, 0o600); err != nil {
		t.Fatal(err)
	}
	waiver := dc.StubWaiver{TaskID: "TASK-AST", Path: "src/t.rs", Reason: "the parser lands in the next task"}
	if err := waiver.Sign("lead-1", priv); err != nil {
		t.Fatal(err)
	}
	waiversJSON, err := json.Marshal(dc.StubWaiverSet{Waivers: []dc.StubWaiver{waiver}})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(dc.StubWaiversRel)), waiversJSON, 0o600); err != nil {
		t.Fatal(err)
	}
	in.Root = root
	waivedGaps, waivedMeta := verify.Run(context.Background(), in)
	waivedByType := gapsByType(waivedGaps)
	declared := waivedByType["stub_declared"]
	if len(declared) != 1 || declared[0].Blocking || declared[0].Severity != "low" ||
		!strings.Contains(declared[0].Description, "the parser lands in the next task") {
		t.Errorf("waived stub_declared = %+v, want one non-blocking low-severity gap", declared)
	}
	if n := len(waivedByType["stub_detected"]); n != 0 {
		t.Errorf("a validly waived allow-stub produced %d stub_detected gaps", n)
	}
	waivedResult := verify.ToMCP("TASK-AST", waivedGaps, waivedMeta)
	waivedRouted := map[string]string{}
	for _, a := range append(waivedResult.NextActions, waivedResult.AdvisoryActions...) {
		waivedRouted[a.GapType] = a.Category
	}
	if waivedRouted["stub_declared"] != "review" {
		t.Errorf("stub_declared routed to %q, want %q", waivedRouted["stub_declared"], "review")
	}
}

// TestAnUnconfiguredVerifierSaysSoRatherThanReportingClean is the honesty
// invariant at the most common state: dcverify is an optional component, so
// most repositories run without it.
//
// `rigor_applied: []` is what this host reported for every run before the
// wiring landed, and it is still what it reports here — but now it cannot be
// read as "the gates found nothing", because a reason travels beside it.
func TestAnUnconfiguredVerifierSaysSoRatherThanReportingClean(t *testing.T) {
	in := withRigor(t, "TASK-NORIGOR", "enforce")
	in.Rigor = nil

	gaps, meta := verify.Run(context.Background(), in)
	result := verify.ToMCP("TASK-NORIGOR", gaps, meta)

	if len(result.RigorApplied) != 0 {
		t.Fatalf("rigor_applied=%v for a run with no verifier", result.RigorApplied)
	}
	if result.RigorSkippedReason == "" {
		t.Fatal("an empty rigor_applied with no reason beside it reads as a clean rigor pass; " +
			"that ambiguity is what this pair exists to remove")
	}
	// The reason has to be actionable, not merely present.
	if !strings.Contains(result.RigorSkippedReason, "dcverify") {
		t.Errorf("rigor_skipped_reason=%q does not name what is missing", result.RigorSkippedReason)
	}
	// No verifier ran, so no rigor gap may appear — the reason is the report.
	for _, g := range gaps {
		if g.GapType == "security_risk" || g.GapType == "stub_detected" {
			t.Errorf("a gap from a gate that never ran: %+v", g)
		}
	}
}

// TestAVerifierThatCannotRunIsABlockingGapNotASkip is the case the rest of the
// discipline turns on: the operator installed these gates, and this run did not
// get them.
//
// A skip here would be the exact failure the harness's policy layer exists to
// prevent — a check that could not run reporting the same thing as a check that
// ran and passed — committed by the layer that enforces it.
func TestAVerifierThatCannotRunIsABlockingGapNotASkip(t *testing.T) {
	broken := filepath.Join(t.TempDir(), "broken-dcverify")
	// #nosec G306 -- an executable stand-in; the execute bit is the point.
	if err := os.WriteFile(broken, []byte("#!/bin/sh\nexit 3\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	in := withRigor(t, "TASK-BROKEN", "enforce")
	in.Rigor = dcverify.New(broken, t.TempDir())

	gaps, meta := verify.Run(context.Background(), in)
	result := verify.ToMCP("TASK-BROKEN", gaps, meta)

	if len(result.RigorApplied) != 0 {
		t.Errorf("rigor_applied=%v for a verifier that failed", result.RigorApplied)
	}
	unavailable := gapsByType(gaps)["rigor_check_unavailable"]
	if len(unavailable) != 1 {
		t.Fatalf("gaps=%+v, want one rigor_check_unavailable", gaps)
	}
	if !unavailable[0].Blocking {
		t.Error("a configured verifier that could not run must block")
	}
	if result.Passed || result.Status != "blocked" {
		t.Fatalf("a run whose credential scan did not happen must not verify: status=%s passed=%v",
			result.Status, result.Passed)
	}

	// And it must stay blocking under advisory, where an ordinary quality gap
	// is demoted. This is the absence of evidence about credentials, not a
	// finding an operator can weigh.
	_, advisoryPassed := verify.StatusFromGaps(gaps, "advisory")
	if advisoryPassed {
		t.Error("advisory mode demoted a rigor gate that could not run")
	}
}

// TestAnEmptyDiffSkipsTheGatesWithoutClaimingThem. The gates read added lines;
// a task with no work has none. That is a legitimate skip and not a failure —
// but it is still a skip, and must not be recorded as gates applied.
func TestAnEmptyDiffSkipsTheGatesWithoutClaimingThem(t *testing.T) {
	in := withRigor(t, "TASK-EMPTY", "enforce")
	in.DiffContent, in.DiffEmpty, in.ChangedFiles, in.WorkPresent = "", true, nil, false

	gaps, meta := verify.Run(context.Background(), in)
	result := verify.ToMCP("TASK-EMPTY", gaps, meta)

	if len(result.RigorApplied) != 0 {
		t.Errorf("rigor_applied=%v for an empty diff", result.RigorApplied)
	}
	if result.RigorSkippedReason == "" {
		t.Error("a skipped rigor pass needs a reason")
	}
	// The pre-existing coverage wording is unchanged for this case, which is
	// what the leased/CLI goldens pin.
	if result.CoverageSkippedReason != "no diff to measure" {
		t.Errorf("coverage_skipped_reason=%q", result.CoverageSkippedReason)
	}
}

// TestACoverageProfileMeasuresTheDiff is the third gate, which is the one that
// only runs when it is given something to measure.
func TestACoverageProfileMeasuresTheDiff(t *testing.T) {
	// Two added lines in a file the profile covers only halfway. `handler.rs`
	// carries the planted findings too, so this also proves the two halves
	// coexist in one report.
	profile := filepath.Join(t.TempDir(), "lcov.info")
	lcov := "SF:src/handler.rs\nDA:1,1\nDA:2,0\nDA:3,0\nDA:4,1\nend_of_record\n"
	if err := os.WriteFile(profile, []byte(lcov), 0o600); err != nil {
		t.Fatal(err)
	}
	in := withRigor(t, "TASK-COVER", "enforce")
	in.CoveragePath = profile

	gaps, meta := verify.Run(context.Background(), in)
	result := verify.ToMCP("TASK-COVER", gaps, meta)

	if !result.CoverageMeasured {
		t.Fatal("a profile was supplied, so coverage was measured")
	}
	if result.CoverageSkippedReason != "" {
		t.Errorf("coverage_skipped_reason=%q for a measured run", result.CoverageSkippedReason)
	}
	if !slicesContains(result.RigorApplied, dcverify.GateDiffCoverage) {
		t.Errorf("rigor_applied=%v omits the coverage gate that ran", result.RigorApplied)
	}

	unexercised := gapsByType(gaps)["diff_not_exercised"]
	if len(unexercised) != 1 {
		t.Fatalf("diff_not_exercised gaps=%+v, want one for the half-covered file", unexercised)
	}
	// Signal-first by documented design: surfaced, not blocking.
	if unexercised[0].Blocking {
		t.Error("diff coverage is signal-first; it must not block on its own")
	}
	if !strings.Contains(unexercised[0].Evidence[0], "src/handler.rs") {
		t.Errorf("the gap must name the file: %+v", unexercised[0].Evidence)
	}
}

// TestTheCLIPayloadCarriesTheSameRigorAccount. Two surfaces read this — MCP
// `verify_task` and `devcouncil verify --json` — and an operator reading the
// CLI must not see a cleaner story than the agent reading MCP.
func TestTheCLIPayloadCarriesTheSameRigorAccount(t *testing.T) {
	in := withRigor(t, "TASK-CLIRIGOR", "enforce")
	in.Rigor = nil

	gaps, meta := verify.Run(context.Background(), in)
	mcp := verify.ToMCP("TASK-CLIRIGOR", gaps, meta)
	cli := verify.ToCLITask("TASK-CLIRIGOR", gaps, meta)

	if cli.RigorSkippedReason != mcp.RigorSkippedReason {
		t.Errorf("cli reason=%q, mcp reason=%q", cli.RigorSkippedReason, mcp.RigorSkippedReason)
	}
	if len(cli.RigorApplied) != len(mcp.RigorApplied) {
		t.Errorf("cli rigor_applied=%v, mcp=%v", cli.RigorApplied, mcp.RigorApplied)
	}
}

func slicesContains(haystack []string, needle string) bool {
	for _, item := range haystack {
		if item == needle {
			return true
		}
	}
	return false
}

func TestReviewerRequiredOnHardRequiresSignedReviewWithoutLLMCriterion(t *testing.T) {
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, "docs"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "docs/rubric.md"), []byte(rubricBody), 0o600); err != nil {
		t.Fatal(err)
	}
	writeSigners(t, root, testKeyID, testPriv)
	signers, err := dc.LoadReviewSigners(root)
	if err != nil {
		t.Fatal(err)
	}

	cfg := verify.DefaultVerificationConfig()
	cfg.Rigor.ReviewerRequiredOnHard = true

	baseInput := func(difficulty string, reviews verify.ReviewEvidence) verify.Input {
		return verify.Input{
			Task: &store.Task{
				ID:            "TASK-HARD-REVIEW",
				Difficulty:    difficulty,
				PlannedFiles:  []dc.PlannedFile{{Path: "src/app.go", AllowedChange: dc.ChangeModify}},
				ExpectedTests: []string{"go test ./..."},
			},
			Root:               root,
			GateMode:           "enforce",
			Difficulty:         difficulty,
			AllowNoRigor:       true,
			ChangedFiles:       []string{"src/app.go"},
			DiffContent:        "diff --git a/src/app.go b/src/app.go\n",
			WorkPresent:        true,
			VerificationConfig: cfg,
			Reviews:            reviews,
			RunCommand: func(string) verify.CommandOutcome {
				return verify.CommandOutcome{ExitCode: 0, Stdout: "ok  \texample.com/p\t0.01s\n", OutputCaptured: true}
			},
		}
	}

	// Hard task with no signed review -> blocking llm_review_unproven in enforce and advisory modes.
	noReview := verify.ReviewEvidence{
		Subject: reviewedSubject,
		Root:    root,
		Signers: signers,
	}
	gaps, meta := verify.Run(context.Background(), baseInput("hard", noReview))
	res := verify.ToMCP("TASK-HARD-REVIEW", gaps, meta)
	if res.Status != "blocked" || res.Passed {
		t.Fatalf("hard task without signed review: status=%q passed=%v, want blocked/false", res.Status, res.Passed)
	}
	reviewGaps := gapsByType(gaps)["llm_review_unproven"]
	if len(reviewGaps) != 1 || !reviewGaps[0].Blocking {
		t.Fatalf("want 1 blocking llm_review_unproven gap, got %+v", reviewGaps)
	}
	if advStatus, advPassed := verify.StatusFromGaps(gaps, "advisory"); advStatus != "blocked" || advPassed {
		t.Fatalf("advisory mode must not demote llm_review_unproven: status=%q passed=%v", advStatus, advPassed)
	}

	// Hard task with valid signed review matching current working-tree subject -> clean pass.
	rec := goodReview()
	rec.TaskID = "TASK-HARD-REVIEW"
	rec.AcceptanceCriterionID = "HARD-REVIEW"
	withValidReview := verify.ReviewEvidence{
		Subject:     reviewedSubject,
		TaskReviews: []store.StoredReview{stored(10, rec)},
		Root:        root,
		Signers:     signers,
	}
	passGaps, passMeta := verify.Run(context.Background(), baseInput("hard", withValidReview))
	passRes := verify.ToMCP("TASK-HARD-REVIEW", passGaps, passMeta)
	if passRes.Status != "verified" || !passRes.Passed {
		t.Fatalf("hard task with valid signed review: status=%q passed=%v gaps=%+v reasons=%v",
			passRes.Status, passRes.Passed, passGaps, passRes.DegradedReasons)
	}
	if got := gapsByType(passGaps)["llm_review_unproven"]; len(got) != 0 {
		t.Fatalf("unexpected llm_review_unproven gaps: %+v", got)
	}

	// Hard task with signed VerdictFailed review and zero findings -> blocks in enforce and advisory modes.
	failedNoFindings := goodReview()
	failedNoFindings.TaskID = "TASK-HARD-REVIEW"
	failedNoFindings.AcceptanceCriterionID = "HARD-REVIEW"
	failedNoFindings.Verdict = dc.VerdictFailed
	failedNoFindings.Findings = nil
	withFailedNoFindings := verify.ReviewEvidence{
		Subject:     reviewedSubject,
		TaskReviews: []store.StoredReview{stored(11, failedNoFindings)},
		Root:        root,
		Signers:     signers,
	}
	failedGaps, failedMeta := verify.Run(context.Background(), baseInput("hard", withFailedNoFindings))
	failedRes := verify.ToMCP("TASK-HARD-REVIEW", failedGaps, failedMeta)
	if failedRes.Status != "blocked" || failedRes.Passed {
		t.Fatalf("hard task with failed verdict and zero findings: status=%q passed=%v, want blocked/false",
			failedRes.Status, failedRes.Passed)
	}
	failedReviewGaps := gapsByType(failedGaps)["llm_review_unproven"]
	if len(failedReviewGaps) != 1 || !failedReviewGaps[0].Blocking {
		t.Fatalf("want 1 blocking llm_review_unproven gap for failed verdict, got %+v", failedReviewGaps)
	}
	if evidence := strings.Join(failedReviewGaps[0].Evidence, " | "); !strings.Contains(evidence, `recorded verdict "failed"`) {
		t.Fatalf("expected failed verdict reason in evidence, got %q", evidence)
	}
	if advStatus, advPassed := verify.StatusFromGaps(failedGaps, "advisory"); advStatus != "blocked" || advPassed {
		t.Fatalf("advisory mode must not demote llm_review_unproven on failed verdict: status=%q passed=%v", advStatus, advPassed)
	}

	// Hard task with signed VerdictFailed review and an open blocker -> blocks and reports both verdict and blocker.
	failedWithBlocker := goodReview()
	failedWithBlocker.TaskID = "TASK-HARD-REVIEW"
	failedWithBlocker.AcceptanceCriterionID = "HARD-REVIEW"
	failedWithBlocker.Verdict = dc.VerdictFailed
	failedWithBlocker.Findings = []dc.ReviewFinding{
		{ID: "F1", Severity: dc.SeverityBlocker, Summary: "missing rollback", Resolution: dc.ResolutionOpen},
	}
	withFailedBlocker := verify.ReviewEvidence{
		Subject:     reviewedSubject,
		TaskReviews: []store.StoredReview{stored(12, failedWithBlocker)},
		Root:        root,
		Signers:     signers,
	}
	blockerGaps, blockerMeta := verify.Run(context.Background(), baseInput("hard", withFailedBlocker))
	blockerRes := verify.ToMCP("TASK-HARD-REVIEW", blockerGaps, blockerMeta)
	if blockerRes.Status != "blocked" || blockerRes.Passed {
		t.Fatalf("hard task with failed verdict and open blocker: status=%q passed=%v, want blocked/false",
			blockerRes.Status, blockerRes.Passed)
	}
	blockerReviewGaps := gapsByType(blockerGaps)["llm_review_unproven"]
	if len(blockerReviewGaps) != 1 || !blockerReviewGaps[0].Blocking {
		t.Fatalf("want 1 blocking llm_review_unproven gap for failed verdict with blocker, got %+v", blockerReviewGaps)
	}
	blockerEvidence := strings.Join(blockerReviewGaps[0].Evidence, " | ")
	if !strings.Contains(blockerEvidence, `recorded verdict "failed"`) {
		t.Fatalf("expected failed verdict reason in evidence, got %q", blockerEvidence)
	}
	if !strings.Contains(blockerEvidence, "F1 (missing rollback)") {
		t.Fatalf("expected open blocker reason in evidence alongside verdict, got %q", blockerEvidence)
	}
	if advStatus, advPassed := verify.StatusFromGaps(blockerGaps, "advisory"); advStatus != "blocked" || advPassed {
		t.Fatalf("advisory mode must not demote llm_review_unproven on failed verdict with blocker: status=%q passed=%v", advStatus, advPassed)
	}

	// Newer signed VerdictFailed review (zero findings) blocks even when an older VerdictPassed review exists.
	withNewerFailed := verify.ReviewEvidence{
		Subject:     reviewedSubject,
		TaskReviews: []store.StoredReview{stored(13, failedNoFindings), stored(10, rec)},
		Root:        root,
		Signers:     signers,
	}
	newerFailedGaps, newerFailedMeta := verify.Run(context.Background(), baseInput("hard", withNewerFailed))
	newerFailedRes := verify.ToMCP("TASK-HARD-REVIEW", newerFailedGaps, newerFailedMeta)
	if newerFailedRes.Status != "blocked" || newerFailedRes.Passed {
		t.Fatalf("newer failed verdict must block despite older passed review: status=%q passed=%v, want blocked/false",
			newerFailedRes.Status, newerFailedRes.Passed)
	}
	newerReviewGaps := gapsByType(newerFailedGaps)["llm_review_unproven"]
	if len(newerReviewGaps) != 1 || !strings.Contains(strings.Join(newerReviewGaps[0].Evidence, " | "), `review 13 recorded verdict "failed"`) {
		t.Fatalf("expected review 13 failed verdict reason, got %+v", newerReviewGaps)
	}

	// Easy task with reviewer_required_on_hard=true and no review -> passes cleanly.
	easyGaps, easyMeta := verify.Run(context.Background(), baseInput("easy", noReview))
	easyRes := verify.ToMCP("TASK-HARD-REVIEW", easyGaps, easyMeta)
	if easyRes.Status != "verified" || !easyRes.Passed {
		t.Fatalf("easy task should not require hard review: status=%q passed=%v gaps=%+v", easyRes.Status, easyRes.Passed, easyGaps)
	}
}

func TestCoarseAcceptanceProofModeControlsVerdictDegradation(t *testing.T) {
	makeInput := func(mode, difficulty string) verify.Input {
		cfg := verify.DefaultVerificationConfig()
		cfg.Rigor.CoarseAcceptanceProof = mode
		return verify.Input{
			Task: &store.Task{
				ID:                     "TASK-COARSE-MODE",
				Difficulty:             difficulty,
				RequirementIDs:         []string{"REQ-1"},
				AcceptanceCriterionIDs: []string{"AC-1"},
				PlannedFiles:           []dc.PlannedFile{{Path: "src/a.go", AllowedChange: dc.ChangeModify}},
				ExpectedTests:          []string{"go test ./..."},
			},
			GateMode:           "enforce",
			Difficulty:         difficulty,
			AllowNoRigor:       true,
			ChangedFiles:       []string{"src/a.go"},
			DiffContent:        "diff --git a/src/a.go b/src/a.go\n",
			WorkPresent:        true,
			VerificationConfig: cfg,
			RunCommand: func(string) verify.CommandOutcome {
				return verify.CommandOutcome{ExitCode: 0, Stdout: "ok  \texample.com/p\t0.01s\n", OutputCaptured: true}
			},
			Requirements: store.LinkedRequirements{Requirements: []dc.Requirement{{
				ID: "REQ-1", Priority: dc.PriorityHigh, Source: dc.SourceUser,
				AcceptanceCriteria: []dc.AcceptanceCriterion{
					{ID: "AC-1", Description: "unit tested", Method: dc.VerifyUnitTest, Required: true},
				},
			}}},
		}
	}

	cases := []struct {
		mode         string
		difficulty   string
		wantDegraded bool
	}{
		{mode: "off", difficulty: "easy", wantDegraded: false},
		{mode: "off", difficulty: "hard", wantDegraded: false},
		{mode: "never", difficulty: "hard", wantDegraded: false},
		{mode: "hard", difficulty: "easy", wantDegraded: false},
		{mode: "hard", difficulty: "hard", wantDegraded: true},
		{mode: "always", difficulty: "easy", wantDegraded: true},
		{mode: "always", difficulty: "hard", wantDegraded: true},
	}

	for _, tc := range cases {
		t.Run(tc.mode+"_"+tc.difficulty, func(t *testing.T) {
			gaps, meta := verify.Run(context.Background(), makeInput(tc.mode, tc.difficulty))
			res := verify.ToMCP("TASK-COARSE-MODE", gaps, meta)
			coarse := gapsByType(gaps)["coarse_acceptance_proof"]
			if len(coarse) != 1 || coarse[0].Blocking {
				t.Fatalf("want 1 non-blocking coarse_acceptance_proof gap, got %+v", coarse)
			}
			if tc.wantDegraded {
				if res.Status != "degraded" || res.Passed {
					t.Fatalf("mode=%q difficulty=%q: got status=%q passed=%v, want degraded/false",
						tc.mode, tc.difficulty, res.Status, res.Passed)
				}
				sawReason := false
				for _, r := range res.DegradedReasons {
					if strings.Contains(r, "coarse_acceptance_proof") {
						sawReason = true
						break
					}
				}
				if !sawReason {
					t.Fatalf("expected coarse_acceptance_proof in DegradedReasons, got %v", res.DegradedReasons)
				}
			} else {
				if res.Status != "verified" || !res.Passed {
					t.Fatalf("mode=%q difficulty=%q: got status=%q passed=%v reasons=%v, want verified/true",
						tc.mode, tc.difficulty, res.Status, res.Passed, res.DegradedReasons)
				}
			}
		})
	}
}

func TestEffortHeuristicsMinAddedLinesPerPlannedFile(t *testing.T) {
	const twoLineDiff = `diff --git a/src/small.rs b/src/small.rs
--- a/src/small.rs
+++ b/src/small.rs
@@ -1,0 +1,2 @@
+pub fn answer() -> i32 { 42 }
+pub fn double(x: i32) -> i32 { x * 2 }
`
	makeInput := func(difficulty string) verify.Input {
		cfg := verify.DefaultVerificationConfig()
		cfg.Rigor.EffortHeuristics = "hard"
		cfg.Rigor.MinAddedLinesPerPlannedFile = 5
		return verify.Input{
			Task: &store.Task{
				ID:            "TASK-EFFORT",
				Difficulty:    difficulty,
				PlannedFiles:  []dc.PlannedFile{{Path: "src/small.rs", AllowedChange: dc.ChangeModify}},
				ExpectedTests: []string{"go test ./..."},
			},
			GateMode:           "enforce",
			Difficulty:         difficulty,
			ChangedFiles:       []string{"src/small.rs"},
			DiffContent:        twoLineDiff,
			WorkPresent:        true,
			VerificationConfig: cfg,
			Rigor:              dcverify.New(testsupport.DCVerify(t), t.TempDir()),
			RunCommand: func(string) verify.CommandOutcome {
				return verify.CommandOutcome{ExitCode: 0, Stdout: "ok  \texample.com/p\t0.01s\n", OutputCaptured: true}
			},
		}
	}

	hardGaps, _ := verify.Run(context.Background(), makeInput("hard"))
	hardLow := gapsByType(hardGaps)["low_substance"]
	if len(hardLow) != 1 {
		t.Fatalf("hard task below min_added_lines_per_planned_file: got %d low_substance gaps (all=%+v), want 1",
			len(hardLow), hardGaps)
	}
	if hardLow[0].File == nil || *hardLow[0].File != "src/small.rs" {
		t.Errorf("low_substance gap file = %v, want src/small.rs", hardLow[0].File)
	}
	if !strings.Contains(hardLow[0].Description, "min_added_lines_per_planned_file") {
		t.Errorf("low_substance description = %q, want mention of min_added_lines_per_planned_file", hardLow[0].Description)
	}

	easyGaps, _ := verify.Run(context.Background(), makeInput("easy"))
	if easyLow := gapsByType(easyGaps)["low_substance"]; len(easyLow) != 0 {
		t.Fatalf("easy task with effort_heuristics=hard should emit no threshold gap, got %+v", easyLow)
	}
}

func TestTestRigorGapsBlockEnforceAndDemoteAdvisory(t *testing.T) {
	cases := []struct {
		name        string
		path        string
		wantGapType string
		diff        string
	}{
		{
			name:        "rust_skipped_test",
			path:        "src/t_test.rs",
			wantGapType: "skipped_test",
			diff: `diff --git a/src/t_test.rs b/src/t_test.rs
new file mode 100644
--- /dev/null
+++ b/src/t_test.rs
@@ -0,0 +1,5 @@
+#[test]
+#[ignore]
+fn later() {
+    assert_eq!(1 + 1, 2);
+}
`,
		},
		{
			name:        "rust_assert_free_test",
			path:        "src/t_test.rs",
			wantGapType: "assert_free_test",
			diff: `diff --git a/src/t_test.rs b/src/t_test.rs
new file mode 100644
--- /dev/null
+++ b/src/t_test.rs
@@ -0,0 +1,5 @@
+#[test]
+fn hollow() {
+    let total = 1 + 1;
+    let _ = total;
+}
`,
		},
		{
			name:        "go_skipped_test",
			path:        "pkg/route_test.go",
			wantGapType: "skipped_test",
			diff: `diff --git a/pkg/route_test.go b/pkg/route_test.go
new file mode 100644
--- /dev/null
+++ b/pkg/route_test.go
@@ -0,0 +1,10 @@
+package pkg
+
+import "testing"
+
+func TestRoute(t *testing.T) {
+	t.Skip("flaky")
+	if 1 != 1 {
+		t.Fatal("unreachable")
+	}
+}
`,
		},
		{
			name:        "go_assert_free_test",
			path:        "pkg/route_test.go",
			wantGapType: "assert_free_test",
			diff: `diff --git a/pkg/route_test.go b/pkg/route_test.go
new file mode 100644
--- /dev/null
+++ b/pkg/route_test.go
@@ -0,0 +1,8 @@
+package pkg
+
+import "testing"
+
+func TestHollow(t *testing.T) {
+	total := 1 + 1
+	_ = total
+}
`,
		},
		{
			name:        "python_skipped_test",
			path:        "tests/test_sync.py",
			wantGapType: "skipped_test",
			diff: `diff --git a/tests/test_sync.py b/tests/test_sync.py
new file mode 100644
--- /dev/null
+++ b/tests/test_sync.py
@@ -0,0 +1,6 @@
+import pytest
+
+
+@pytest.mark.skip(reason="later")
+def test_sync():
+    assert 1 + 1 == 2
`,
		},
		{
			name:        "python_assert_free_test",
			path:        "tests/test_sync.py",
			wantGapType: "assert_free_test",
			diff: `diff --git a/tests/test_sync.py b/tests/test_sync.py
new file mode 100644
--- /dev/null
+++ b/tests/test_sync.py
@@ -0,0 +1,3 @@
+def test_hollow():
+    total = 1 + 1
+    return total
`,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			makeIn := func(mode string) verify.Input {
				in := withRigor(t, "TASK-RIGOR-"+tc.name, mode)
				in.Task.PlannedFiles = []dc.PlannedFile{{Path: tc.path, AllowedChange: dc.ChangeCreate}}
				in.Task.ExpectedTests = []string{"go test ./..."}
				in.ChangedFiles = []string{tc.path}
				in.DiffContent = tc.diff
				in.RunCommand = func(string) verify.CommandOutcome {
					return verify.CommandOutcome{ExitCode: 0, Stdout: "ok  \texample.com/p\t0.01s\n", OutputCaptured: true}
				}
				return in
			}

			// Enforce mode must block and route to NextActions under add_test.
			enforceGaps, enforceMeta := verify.Run(context.Background(), makeIn("enforce"))
			enforceRes := verify.ToMCP("TASK-RIGOR-"+tc.name, enforceGaps, enforceMeta)
			if enforceRes.Status != "blocked" || enforceRes.Passed {
				t.Errorf("enforce: got status=%q passed=%v, want blocked/false (gaps=%+v)",
					enforceRes.Status, enforceRes.Passed, enforceGaps)
			}
			got := gapsByType(enforceGaps)[tc.wantGapType]
			if len(got) != 1 || !got[0].Blocking {
				t.Errorf("enforce: %s gaps = %+v, want exactly one blocking gap", tc.wantGapType, got)
			}
			foundNext := false
			for _, a := range enforceRes.NextActions {
				if a.GapType == tc.wantGapType && a.Category == "add_test" {
					foundNext = true
					break
				}
			}
			if !foundNext {
				t.Errorf("enforce: expected %s in NextActions with category add_test, got next=%+v advisory=%+v",
					tc.wantGapType, enforceRes.NextActions, enforceRes.AdvisoryActions)
			}

			// Advisory and warn modes must demote the gap and verify clean (not degraded).
			for _, mode := range []string{"advisory", "warn"} {
				advGaps, advMeta := verify.Run(context.Background(), makeIn(mode))
				advRes := verify.ToMCP("TASK-RIGOR-"+tc.name, advGaps, advMeta)
				if advRes.Status != "verified" || !advRes.Passed {
					t.Errorf("%s: got status=%q passed=%v degraded=%v, want verified/true",
						mode, advRes.Status, advRes.Passed, advRes.DegradedReasons)
				}
				if len(advRes.BlockingGaps) != 0 {
					t.Errorf("%s: expected no blocking gaps after demotion, got %+v", mode, advRes.BlockingGaps)
				}
				demoted := gapsByType(verify.DemoteForMode(advGaps, mode))[tc.wantGapType]
				if len(demoted) != 1 || demoted[0].Blocking {
					t.Errorf("%s: demoted %s gaps = %+v, want one non-blocking gap", mode, tc.wantGapType, demoted)
				}
				foundAdvisory := false
				for _, a := range advRes.AdvisoryActions {
					if a.GapType == tc.wantGapType && a.Category == "add_test" {
						foundAdvisory = true
						break
					}
				}
				if !foundAdvisory {
					t.Errorf("%s: expected %s in AdvisoryActions with category add_test, got next=%+v advisory=%+v",
						mode, tc.wantGapType, advRes.NextActions, advRes.AdvisoryActions)
				}
			}
		})
	}
}
