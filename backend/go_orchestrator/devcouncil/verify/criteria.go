package verify

// Acceptance-criterion dispatch.
//
// A task names the acceptance criteria it is accountable for, and each
// criterion names how it is to be proved (dc.VerificationMethod). Before this
// file the method was validated in dc/requirement.go and read by nothing: a
// criterion verified "by unit_test" was treated exactly like one with no
// method, and a task whose criteria nothing could discharge verified clean.
//
// Every method now resolves to one of two outcomes. Either it has an executor
// in criterionExecutors and is discharged by evidence this run produced, or
// it does not and the criterion becomes a blocking
// unsupported_verification_method gap. There is no third outcome where a
// criterion is simply not looked at.
//
// A caller may opt a run into an evidence bundle (Input.Evidence). Then a
// criterion the verification commands would discharge must also pass on its
// own verdict in the checked bundle. The bundle is a further requirement and
// never a substitute: passing commands do not stand in for a criterion it does
// not prove, and it does not stand in for commands that discharge nothing.

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// criterionExecutor names the evidence that discharges a criterion.
type criterionExecutor string

// executorCommands discharges a static_check criterion when the task's
// verification commands (expected_tests, falling back to allowed_commands) all
// ran and passed.
const executorCommands criterionExecutor = "verification_commands"

// executorTestCommands discharges unit_test and integration_test criteria only
// when all verification commands passed AND at least one of them is a
// recognized, attested test-runner command (preventing trivial exit-0 commands
// such as `true` from discharging test criteria).
const executorTestCommands criterionExecutor = "test_runner_commands"

// executorReview discharges a criterion from a recorded review
// (dc.ReviewRecord) of exactly the content under verification; see
// judgeReview. Passing commands never discharge it: a test that ran is not a
// reader who judged.
const executorReview criterionExecutor = "review_record"

// criterionExecutors maps each method verify can discharge to its executor.
//
// manual is absent on purpose: verify cannot observe a person checking
// something, so a required manual criterion blocks until it is re-planned or
// an executor that records a person's sign-off exists. A method added to
// dc.VerificationMethods must be added here or it lands in the unsupported
// branch; criteria_test.go walks the whole list.
var criterionExecutors = map[dc.VerificationMethod]criterionExecutor{
	dc.VerifyUnitTest:        executorTestCommands,
	dc.VerifyIntegrationTest: executorTestCommands,
	dc.VerifyStaticCheck:     executorCommands,
	dc.VerifyLLMReview:       executorReview,
}

// ReviewEvidence is what verify read to judge llm_review criteria.
//
// Every field that could not be filled carries its error rather than an empty
// value: "no review was recorded" and "the reviews could not be read" are
// different facts, and only the first is the agent's to fix.
type ReviewEvidence struct {
	// Subject is WorkingTreeSubject ("tree-sha256:...") for the content under
	// verification (always computed as the fail-closed whole-tree baseline).
	Subject    string
	SubjectErr error
	// BlastSubject is the optional blast-cone-scoped AST subject
	// ("blast-ast-sha256:...") computed by BlastASTSubject when a fresh DevMap
	// index and complete blast coverage are available. Empty when unavailable
	// or degraded (fail-closed fallback to WorkingTreeSubject).
	BlastSubject string
	// Recheck names the content again after the verification commands have
	// run. Nil skips the recheck (a caller that runs none). A command that
	// changes the tree — a generator, a formatter — would otherwise have its
	// output judged against a review of what came before.
	Recheck func() (string, error)
	// ByCriterion is each llm_review criterion's reviews, newest first.
	ByCriterion map[string][]store.StoredReview
	// TaskReviews holds all reviews recorded for the task (newest first) when
	// loaded for task-level review gating (reviewer_required_on_hard) without
	// per-criterion llm_review entries.
	TaskReviews []store.StoredReview
	ReadErr     error
	// Root is where the rubric a review names is read from.
	Root string
	// Signers are the keys the repository trusts to sign reviews. A record
	// discharges only when its signature checks against one of them, so a
	// record the agent wrote without the harness's key does not. SignersErr
	// is set when they could not be loaded, and then every criterion blocks.
	Signers    dc.ReviewSigners
	SignersErr error
}

// ReviewsNeeded names the claimed criteria that are llm_review criteria in
// linked,
// so a task without one costs no subject computation and no store read.
func ReviewsNeeded(claimed []string, linked store.LinkedRequirements) []string {
	want := make(map[string]bool, len(claimed))
	for _, id := range claimed {
		want[id] = true
	}
	var ids []string
	for _, req := range linked.Requirements {
		for _, ac := range req.AcceptanceCriteria {
			if ac.Method == dc.VerifyLLMReview && want[ac.ID] {
				ids = append(ids, ac.ID)
				want[ac.ID] = false
			}
		}
	}
	return ids
}

// matchesSubject reports whether a stored review's SubjectHash matches either
// the whole-tree WorkingTreeSubject ("tree-sha256:...") or the blast-cone-scoped
// BlastASTSubject ("blast-ast-sha256:..."), preserving full backwards
// compatibility with existing tree-sha256 review records.
func (ev ReviewEvidence) matchesSubject(subjectHash string) bool {
	if subjectHash == "" {
		return false
	}
	if ev.Subject != "" && subjectHash == ev.Subject {
		return true
	}
	if ev.BlastSubject != "" && subjectHash == ev.BlastSubject {
		return true
	}
	return false
}

// LoadReviewEvidence names the content under verification and reads the
// reviews of the given criteria. Failures are carried in the result.
func LoadReviewEvidence(ctx context.Context, root string, client *store.Client, taskID string, criteria []string) ReviewEvidence {
	ev := ReviewEvidence{Root: root, ByCriterion: make(map[string][]store.StoredReview, len(criteria))}
	ev.Subject, ev.SubjectErr = WorkingTreeSubject(ctx, root)
	if HasDevMapIndex(root) {
		if dm := DevMapClient(root); dm != nil {
			defer dm.Close()
			if blastSubj, err := BlastASTSubject(ctx, root, "", dm); err == nil {
				ev.BlastSubject = blastSubj
			}
		}
	}
	ev.Signers, ev.SignersErr = dc.LoadReviewSigners(root)
	if client == nil {
		ev.ReadErr = fmt.Errorf("store unavailable")
		return ev
	}
	if len(criteria) == 0 {
		reviews, err := client.Reviews(ctx, taskID, "")
		if err != nil {
			ev.ReadErr = err
			return ev
		}
		ev.TaskReviews = reviews
		return ev
	}
	for _, id := range criteria {
		reviews, err := client.Reviews(ctx, taskID, id)
		if err != nil {
			ev.ReadErr = err
			return ev
		}
		ev.ByCriterion[id] = reviews
	}
	return ev
}

// maxRubricBytes bounds the rubric read. A standard is prose; a megabyte is
// past any of them.
const maxRubricBytes = 1 << 20

// judgeReview decides whether the reviews of one criterion discharge it for
// the content under verification. It returns the reasons it does not (empty
// when it does) and the record that discharged it.
//
// The review that counts is the newest whose subject is this content. An
// older review of other content is named in the reasons — it is the usual
// state after a fix — but never consulted. A newest-matching row that could
// not be read blocks rather than falling through to an older one: an
// unreadable record is not a missing one.
func judgeReview(taskID string, criterion dc.AcceptanceCriterion, ev ReviewEvidence) (reasons []string, record *dc.ReviewRecord) {
	acID := criterion.ID
	if ev.ReadErr != nil {
		return []string{"the reviews could not be read: " + ev.ReadErr.Error()}, nil
	}
	if ev.SubjectErr != nil {
		return []string{"the content under verification could not be named, so no review can be " +
			"matched to it: " + ev.SubjectErr.Error()}, nil
	}
	if ev.Subject == "" {
		return []string{"the content under verification was not named, so no review can be matched to it"}, nil
	}
	reviews := ev.ByCriterion[acID]
	var match *store.StoredReview
	for i := range reviews {
		if ev.matchesSubject(reviews[i].SubjectHash) {
			match = &reviews[i]
			break
		}
	}
	if match == nil {
		why := "no review of this content (" + ev.Subject + ") is recorded"
		if len(reviews) > 0 {
			why += fmt.Sprintf("; the newest, review %d recorded %s, reviewed %s",
				reviews[0].ID, reviews[0].RecordedAt, reviews[0].SubjectHash)
		}
		return []string{why}, nil
	}
	if match.Err != nil {
		return []string{fmt.Sprintf("review %d of this content cannot be read: %v", match.ID, match.Err)}, nil
	}
	r := match.Record
	// Checked here as well as when the store's reply was decoded: this is the
	// function that discharges, and it must not depend on its caller having
	// validated what it is handed.
	if err := r.Validate(); err != nil {
		return []string{fmt.Sprintf("review %d is not a valid record: %v", match.ID, err)}, nil
	}
	if r.SubjectHash != match.SubjectHash || r.AcceptanceCriterionID != acID || r.TaskID != taskID {
		return []string{fmt.Sprintf("review %d names %s/%s/%s but is filed under %s/%s/%s",
			match.ID, r.TaskID, r.AcceptanceCriterionID, r.SubjectHash, taskID, acID, match.SubjectHash)}, nil
	}
	// The signature is the boundary. A record the harness did not sign — one
	// an agent wrote by any of the ways it can reach the writer — does not
	// discharge, whatever else it says. A loader error blocks rather than
	// opening the gate: a run that could not read the trusted keys has not
	// shown the review is trusted.
	if ev.SignersErr != nil {
		return []string{fmt.Sprintf("the trusted review signers could not be read, so review %d cannot be "+
			"trusted: %v", match.ID, ev.SignersErr)}, nil
	}
	if err := r.VerifySignature(ev.Signers); err != nil {
		return []string{fmt.Sprintf("review %d is not a trusted review: %v", match.ID, err)}, nil
	}
	if r.Verdict != dc.VerdictPassed {
		reasons = append(reasons, fmt.Sprintf("review %d recorded verdict %q, not %q", match.ID, r.Verdict, dc.VerdictPassed))
	}
	if want := dc.CriterionDigest(criterion); r.CriterionSHA256 != want {
		reasons = append(reasons, fmt.Sprintf("review %d answered a different version of %s (criterion "+
			"sha256 %s, now %s): it was re-planned after the review", match.ID, acID, r.CriterionSHA256, want))
	}
	if r.Isolation.Probe != dc.IsolationPassed {
		reasons = append(reasons, fmt.Sprintf("review %d: the isolation probe %s (%s), so the "+
			"reviewers may have seen the author's context", match.ID, r.Isolation.Probe, r.Isolation.Detail))
	}
	if n := r.CompletedReviewers(); n < dc.MinIndependentReviewers {
		reasons = append(reasons, fmt.Sprintf("review %d: %d of %d reviewers completed; at least %d "+
			"independent reviewers must", match.ID, n, len(r.Reviewers), dc.MinIndependentReviewers))
	}
	if why := checkRubric(ev.Root, r.Rubric); why != "" {
		reasons = append(reasons, fmt.Sprintf("review %d: %s", match.ID, why))
	}
	var blockers []string
	for _, f := range r.Findings {
		if f.Severity == dc.SeverityBlocker && f.Resolution == dc.ResolutionOpen {
			blockers = append(blockers, f.ID+" ("+f.Summary+")")
		}
	}
	if len(blockers) > 0 {
		reasons = append(reasons, fmt.Sprintf("review %d left blocker findings open: %s",
			match.ID, strings.Join(blockers, "; ")))
	}
	return reasons, &r
}

// judgeTaskReview decides whether any recorded review for taskID discharges
// task-level review gating (verification.rigor.reviewer_required_on_hard) for
// the content under verification. It checks ev.TaskReviews and all slices in
// ev.ByCriterion, enforcing the same signature, verdict, isolation,
// independent-reviewer, rubric, and open-blocker invariants as judgeReview.
func judgeTaskReview(taskID string, ev ReviewEvidence) (reasons []string, record *dc.ReviewRecord) {
	if ev.ReadErr != nil {
		return []string{"the reviews could not be read: " + ev.ReadErr.Error()}, nil
	}
	if ev.SubjectErr != nil {
		return []string{"the content under verification could not be named, so no review can be " +
			"matched to it: " + ev.SubjectErr.Error()}, nil
	}
	if ev.Subject == "" {
		return []string{"the content under verification was not named, so no review can be matched to it"}, nil
	}
	var candidates []store.StoredReview
	seenID := make(map[int64]struct{})
	appendUnique := func(list []store.StoredReview) {
		for _, sr := range list {
			if sr.ID != 0 {
				if _, dup := seenID[sr.ID]; dup {
					continue
				}
				seenID[sr.ID] = struct{}{}
			}
			candidates = append(candidates, sr)
		}
	}
	appendUnique(ev.TaskReviews)
	if len(ev.ByCriterion) > 0 {
		keys := make([]string, 0, len(ev.ByCriterion))
		for k := range ev.ByCriterion {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			appendUnique(ev.ByCriterion[k])
		}
	}
	var match *store.StoredReview
	for i := range candidates {
		if ev.matchesSubject(candidates[i].SubjectHash) {
			match = &candidates[i]
			break
		}
	}
	if match == nil {
		why := "no review of this content (" + ev.Subject + ") is recorded"
		if len(candidates) > 0 {
			why += fmt.Sprintf("; the newest, review %d recorded %s, reviewed %s",
				candidates[0].ID, candidates[0].RecordedAt, candidates[0].SubjectHash)
		}
		return []string{why}, nil
	}
	if match.Err != nil {
		return []string{fmt.Sprintf("review %d of this content cannot be read: %v", match.ID, match.Err)}, nil
	}
	r := match.Record
	if err := r.Validate(); err != nil {
		return []string{fmt.Sprintf("review %d is not a valid record: %v", match.ID, err)}, nil
	}
	if r.SubjectHash != match.SubjectHash || r.TaskID != taskID {
		return []string{fmt.Sprintf("review %d names %s/%s but is filed under %s/%s",
			match.ID, r.TaskID, r.SubjectHash, taskID, match.SubjectHash)}, nil
	}
	if ev.SignersErr != nil {
		return []string{fmt.Sprintf("the trusted review signers could not be read, so review %d cannot be "+
			"trusted: %v", match.ID, ev.SignersErr)}, nil
	}
	if err := r.VerifySignature(ev.Signers); err != nil {
		return []string{fmt.Sprintf("review %d is not a trusted review: %v", match.ID, err)}, nil
	}
	if r.Verdict != dc.VerdictPassed {
		reasons = append(reasons, fmt.Sprintf("review %d recorded verdict %q, not %q", match.ID, r.Verdict, dc.VerdictPassed))
	}
	if r.Isolation.Probe != dc.IsolationPassed {
		reasons = append(reasons, fmt.Sprintf("review %d: the isolation probe %s (%s), so the "+
			"reviewers may have seen the author's context", match.ID, r.Isolation.Probe, r.Isolation.Detail))
	}
	if n := r.CompletedReviewers(); n < dc.MinIndependentReviewers {
		reasons = append(reasons, fmt.Sprintf("review %d: %d of %d reviewers completed; at least %d "+
			"independent reviewers must", match.ID, n, len(r.Reviewers), dc.MinIndependentReviewers))
	}
	if why := checkRubric(ev.Root, r.Rubric); why != "" {
		reasons = append(reasons, fmt.Sprintf("review %d: %s", match.ID, why))
	}
	var blockers []string
	for _, f := range r.Findings {
		if f.Severity == dc.SeverityBlocker && f.Resolution == dc.ResolutionOpen {
			blockers = append(blockers, f.ID+" ("+f.Summary+")")
		}
	}
	if len(blockers) > 0 {
		reasons = append(reasons, fmt.Sprintf("review %d left blocker findings open: %s",
			match.ID, strings.Join(blockers, "; ")))
	}
	return reasons, &r
}

// checkRubric reports why the rubric a review names is not the one in the
// repository, or "" when it is: a repository-relative path inside root,
// reached without leaving root through a symlink, whose bytes hash to what
// the review recorded.
func checkRubric(root string, rubric dc.ReviewRubric) string {
	rel := filepath.FromSlash(rubric.Path)
	if filepath.IsAbs(rel) || safefile.RootedOffRoot(rel) || rel != filepath.Clean(rel) || rel == "." ||
		strings.HasPrefix(rel, ".."+string(filepath.Separator)) || rel == ".." {
		return "the rubric path " + rubric.Path + " is not a clean path inside the repository"
	}
	realRoot, err := filepath.EvalSymlinks(root)
	if err != nil {
		return "the repository root cannot be resolved: " + err.Error()
	}
	realPath, err := filepath.EvalSymlinks(filepath.Join(root, rel))
	if err != nil {
		return "the rubric " + rubric.Path + " cannot be read: " + err.Error()
	}
	if inside, err := filepath.Rel(realRoot, realPath); err != nil || inside == ".." ||
		strings.HasPrefix(inside, ".."+string(filepath.Separator)) {
		return "the rubric " + rubric.Path + " resolves outside the repository"
	}
	f, err := os.Open(realPath)
	if err != nil {
		return "the rubric " + rubric.Path + " cannot be read: " + err.Error()
	}
	defer f.Close()
	h := sha256.New()
	n, err := io.Copy(h, io.LimitReader(f, maxRubricBytes+1))
	if err != nil {
		return "the rubric " + rubric.Path + " cannot be read: " + err.Error()
	}
	if n > maxRubricBytes {
		return fmt.Sprintf("the rubric %s is over %d bytes", rubric.Path, maxRubricBytes)
	}
	if got := hex.EncodeToString(h.Sum(nil)); got != rubric.SHA256 {
		return "the rubric " + rubric.Path + " is not the one reviewed against (sha256 " + got +
			", review recorded " + rubric.SHA256 + ")"
	}
	return ""
}

// reviewFindingsGap reports, without blocking, the findings a discharging
// review left for a person: open majors, and anything set aside.
func reviewFindingsGap(taskID, acID string, reqID *string, r *dc.ReviewRecord) *Gap {
	var evidence []string
	for _, f := range r.Findings {
		switch {
		case f.Resolution == dc.ResolutionContested:
			evidence = append(evidence, fmt.Sprintf("contested %s %s: %s — %s", f.Severity, f.ID, f.Summary, f.Note))
		case f.Resolution == dc.ResolutionOpen && f.Severity == dc.SeverityMajor:
			evidence = append(evidence, fmt.Sprintf("open major %s: %s", f.ID, f.Summary))
		}
	}
	if len(evidence) == 0 {
		return nil
	}
	method := string(dc.VerifyLLMReview)
	return &Gap{
		ID:       StableGapID(taskID, "REVIEWFIND", "ac:"+acID),
		Severity: "medium",
		GapType:  "llm_review_findings",
		TaskID:   taskID,
		Description: "The review discharging acceptance criterion " + acID +
			" left findings a person should read.",
		Evidence:                   evidence,
		RecommendedFix:             "Fix or answer each listed finding before the task is accepted.",
		Blocking:                   false,
		RequirementID:              reqID,
		AcceptanceCriterionID:      &acID,
		ExpectedVerificationMethod: &method,
	}
}

// CriterionExecutor reports the executor that discharges method, if any.
func CriterionExecutor(method dc.VerificationMethod) (string, bool) {
	exec, ok := criterionExecutors[method]
	return string(exec), ok
}

// The values of verification_mode: how the task's automated criteria were
// proved. Evidence is claimed only when a bundle proved every one of them.
const (
	verificationModeCoarse   = "coarse"
	verificationModeEvidence = "evidence"
)

// judgeEvidence says why the checked bundle does not prove acID, or returns
// nothing when it does. The criterion's own verdict and the bundle's must both
// be passed: a bundle whose journal is incomplete, or that answers to another
// contract or run, proves none of its criteria.
func judgeEvidence(acID string, report *dcverify.EvidenceCheckResponse, checkErr error) (why string, evidence []string) {
	if checkErr != nil {
		return "the evidence bundle could not be checked",
			[]string{"dcverify evidence-check: " + checkErr.Error()}
	}
	found := false
	for _, c := range report.Criteria {
		if c.ID != acID {
			continue
		}
		found = true
		if c.Verdict != dcverify.EvidenceVerdictPassed {
			evidence = append(evidence, "criterion verdict: "+c.Verdict)
			if c.Reason != "" {
				evidence = append(evidence, "reason: "+c.Reason)
			}
			why = "the evidence bundle's verdict on it is " + c.Verdict
		}
	}
	if !found {
		// A bundle refused as a whole lists no criteria; that is the reason
		// then, not what its contract defines.
		if report.Verdict == dcverify.EvidenceVerdictPassed || len(report.Criteria) > 0 {
			why = "the evidence contract does not define it"
		}
		evidence = append(evidence, "no criterion "+acID+" in the evidence-check report")
	}
	if report.Verdict != dcverify.EvidenceVerdictPassed {
		if why == "" {
			why = "the evidence bundle as a whole is " + report.Verdict
		}
		evidence = append(evidence, "bundle verdict: "+report.Verdict)
		for _, issue := range report.Issues {
			evidence = append(evidence, "issue: "+issue.Code+" ("+issue.Verdict+")")
		}
	}
	return why, evidence
}

// dispatchCriteria turns the criteria a task claims into gaps, and reports the
// run's verification_mode.
//
// commandsPassed is true only when at least one verification command ran and
// every one of them passed. readErr is set when the task's requirements could
// not be read; then every claimed criterion blocks, because a criterion nobody
// could read is not one with nothing to prove.
//
// evidence and evidenceErr are the checked bundle, both nil when the caller
// supplied none. With either set, an automated criterion needs both: what the
// commands would discharge without a bundle, and its own passing verdict in
// this one. bundleJudged counts the criteria the bundle was asked about; zero
// means it proved nothing for this task.
func dispatchCriteria(taskID string, claimed []string, linked store.LinkedRequirements, readErr error, commands []string, commandsPassed bool, reviews ReviewEvidence, evidence *dcverify.EvidenceCheckResponse, evidenceErr error) (gaps []Gap, mode string, bundleJudged int) {
	if len(claimed) == 0 {
		return nil, verificationModeCoarse, 0
	}
	haveEvidence := evidence != nil || evidenceErr != nil
	type located struct {
		requirementID string
		criterion     dc.AcceptanceCriterion
	}
	// One id defined twice the same way is one criterion. Defined twice
	// differently — another method, text or required flag under the same id —
	// it is two claims with one name, and dispatching on either would let the
	// other pass unproven (an llm_review criterion discharged by a unit_test
	// twin's commands). It blocks instead.
	byID := make(map[string]located)
	conflicting := make(map[string][]string)
	for _, req := range linked.Requirements {
		for _, ac := range req.AcceptanceCriteria {
			prev, seen := byID[ac.ID]
			if !seen {
				byID[ac.ID] = located{requirementID: req.ID, criterion: ac}
				continue
			}
			if prev.criterion != ac {
				if len(conflicting[ac.ID]) == 0 {
					conflicting[ac.ID] = []string{prev.requirementID + " (" + string(prev.criterion.Method) + ")"}
				}
				conflicting[ac.ID] = append(conflicting[ac.ID], req.ID+" ("+string(ac.Method)+")")
			}
		}
	}

	var discharged []string
	// provedByBundle and unproved count the criteria that are, or for one that
	// could not be read may be, automated.
	provedByBundle, unproved := 0, 0
	for _, id := range claimed {
		acID := id
		if readErr != nil {
			unproved++
			gaps = append(gaps, unprovenCriterion(taskID, acID, nil, nil, true,
				"The task's requirements could not be read, so acceptance criterion "+acID+
					" cannot be dispatched on its verification method.",
				[]string{"requirements could not be read: " + readErr.Error()}))
			continue
		}
		if defs := conflicting[acID]; len(defs) > 0 {
			unproved++
			gaps = append(gaps, unprovenCriterion(taskID, acID, nil, nil, true,
				"Acceptance criterion "+acID+" is defined differently by more than one linked requirement, "+
					"so which of them the task must prove is ambiguous.",
				[]string{"defined by: " + strings.Join(defs, ", ")}))
			continue
		}
		found, ok := byID[acID]
		if !ok {
			unproved++
			why := []string{"no requirement linked to this task defines " + acID}
			if len(linked.Missing) > 0 {
				why = append(why, "linked requirements with no row: "+strings.Join(linked.Missing, ", "))
			}
			gaps = append(gaps, unprovenCriterion(taskID, acID, nil, nil, true,
				"Acceptance criterion "+acID+" is claimed by this task but defined by no requirement it links to.",
				why))
			continue
		}
		reqID := found.requirementID
		method := string(found.criterion.Method)
		executor, has := criterionExecutors[found.criterion.Method]
		switch {
		case !has:
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "ACMETHOD", "method:"+acID),
				Severity: "high",
				GapType:  "unsupported_verification_method",
				TaskID:   taskID,
				Description: "Acceptance criterion " + acID + " is verified by " + method +
					", which verify has no executor for; it has not been checked.",
				Evidence: []string{"verification_method: " + method},
				RecommendedFix: "Have a person confirm " + acID + " and re-plan it with a method verify " +
					"can discharge (unit_test, integration_test, static_check), or mark it required: false.",
				Blocking:                   found.criterion.Required,
				RequirementID:              &reqID,
				AcceptanceCriterionID:      &acID,
				ExpectedVerificationMethod: &method,
			})
		case executor == executorReview:
			reasons, record := judgeReview(taskID, found.criterion, reviews)
			if len(reasons) > 0 {
				gaps = append(gaps, Gap{
					ID:       StableGapID(taskID, "AC", "ac:"+acID),
					Severity: "high",
					GapType:  "llm_review_unproven",
					TaskID:   taskID,
					Description: "Acceptance criterion " + acID + " (llm_review) is not proved by a " +
						"recorded independent review of the content under verification.",
					Evidence: reasons,
					RecommendedFix: "Have the harness run the reviewers on this content and record the " +
						"review; resolve any open blocker it finds.",
					Blocking:                   found.criterion.Required,
					RequirementID:              &reqID,
					AcceptanceCriterionID:      &acID,
					ExpectedVerificationMethod: &method,
				})
			} else if g := reviewFindingsGap(taskID, acID, &reqID, record); g != nil {
				gaps = append(gaps, *g)
			}
		default:
			// What the commands alone establish, exactly as without a bundle.
			commandsWhy := ""
			switch {
			case len(commands) == 0:
				commandsWhy = "the task has no expected_tests or allowed_commands to run"
			case !commandsPassed:
				commandsWhy = "a verification command failed or could not run"
			case executor == executorTestCommands && !hasAttestedTestRunner(commands):
				commandsWhy = "no attested test-runner command ran (commands such as 'true' cannot discharge " + method + " criteria)"
			}
			if commandsWhy != "" {
				// A bundle is a further requirement, never a substitute: what
				// the commands do not establish it cannot supply.
				if haveEvidence {
					bundleJudged++
					unproved++
				}
				gaps = append(gaps, unprovenCriterion(taskID, acID, &reqID, &method, found.criterion.Required,
					"Acceptance criterion "+acID+" ("+method+") has no passing evidence: "+commandsWhy+".",
					[]string{commandsWhy}))
				continue
			}
			if !haveEvidence {
				discharged = append(discharged, acID)
				continue
			}
			bundleJudged++
			why, reasons := judgeEvidence(acID, evidence, evidenceErr)
			if why == "" {
				provedByBundle++
				continue
			}
			unproved++
			gap := unprovenCriterion(taskID, acID, &reqID, &method, found.criterion.Required,
				"Acceptance criterion "+acID+" ("+method+") has no passing evidence: "+why+".",
				reasons)
			gap.RecommendedFix = "Supply an evidence bundle that dcverify evidence-check passes and that proves " + acID + "."
			gaps = append(gaps, gap)
		}
	}
	if len(discharged) > 0 {
		gaps = append(gaps, Gap{
			ID:       StableGapID(taskID, "COARSEAC"),
			Severity: "low",
			GapType:  "coarse_acceptance_proof",
			TaskID:   taskID,
			Description: "Acceptance criteria " + strings.Join(discharged, ", ") +
				" are proven only by the task's verification commands passing, not by a per-criterion check.",
			Evidence:       []string{"commands: " + strings.Join(commands, "; ")},
			RecommendedFix: "Add a test that exercises each listed criterion specifically.",
			Blocking:       false,
		})
	}
	mode = verificationModeCoarse
	if provedByBundle > 0 && unproved == 0 {
		mode = verificationModeEvidence
	}
	return gaps, mode, bundleJudged
}

func hasAttestedTestRunner(commands []string) bool {
	for _, cmd := range commands {
		if len(classifyTestRunnerStages(cmd)) > 0 {
			return true
		}
	}
	return false
}

func unprovenCriterion(taskID, acID string, reqID, method *string, blocking bool, description string, evidence []string) Gap {
	return Gap{
		ID:                         StableGapID(taskID, "AC", "ac:"+acID),
		Severity:                   "high",
		GapType:                    "acceptance_criteria_unproven",
		TaskID:                     taskID,
		Description:                description,
		Evidence:                   evidence,
		RecommendedFix:             "Provide a passing verification command that proves " + acID + ".",
		Blocking:                   blocking,
		RequirementID:              reqID,
		AcceptanceCriterionID:      &acID,
		ExpectedVerificationMethod: method,
	}
}
