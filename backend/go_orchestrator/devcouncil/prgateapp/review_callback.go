package prgateapp

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// DefaultReviewCallbackPath is the HMAC-authenticated completion callback
	// endpoint on `devcouncil-app` that receives signed `dc.ReviewRecord`
	// attestations from `gitpulse-relay` / Manvi workers.
	DefaultReviewCallbackPath = "/callbacks/manvi-review"

	// ReviewCallbackSchema identifies the versioned completion callback payload.
	ReviewCallbackSchema = "devcouncil.pr_gate.review_callback/v1"

	// MaxReviewCallbackBodyBytes bounds incoming callback payload reads.
	MaxReviewCallbackBodyBytes = 2 << 20 // 2 MiB

	// DefaultReviewCallbackMaxSkew bounds acceptable HMAC timestamp clock skew.
	DefaultReviewCallbackMaxSkew = 5 * time.Minute

	// reviewCallbackTimeout bounds the GitHub calls one callback makes, retries
	// included.
	reviewCallbackTimeout = 75 * time.Second
)

// ReviewCallbackPayload is the HMAC-authenticated completion payload delivered
// to `devcouncil-app` after a dedicated Manvi worker completes `work.review.pr`.
type ReviewCallbackPayload struct {
	Schema                string          `json:"schema"`
	JobID                 string          `json:"job_id"`
	InstallationID        int64           `json:"installation_id"`
	CheckRunID            int64           `json:"check_run_id"`
	Owner                 string          `json:"owner"`
	Repo                  string          `json:"repo"`
	PullNumber            int             `json:"pull_number"`
	BaseSHA               string          `json:"base_sha"`
	HeadSHA               string          `json:"head_sha"`
	IncrementalFromSHA    string          `json:"incremental_from_sha,omitempty"`
	FilesReviewed         []string        `json:"files_reviewed,omitempty"`
	FilesOmitted          []OmittedFile   `json:"files_omitted,omitempty"`
	FilesSkipped          []string        `json:"files_skipped,omitempty"`
	FindingsOverCap       int             `json:"findings_over_cap,omitempty"`
	ReviewersAtCap        int             `json:"reviewers_at_cap,omitempty"`
	ReviewRecord          dc.ReviewRecord `json:"review_record"`
	Summary               string          `json:"summary,omitempty"`
	VerdictRecommendation string          `json:"verdict_recommendation,omitempty"`
	Redaction             string          `json:"redaction,omitempty"`
	Error                 string          `json:"error,omitempty"`
}

// OmittedFile is a changed file that the reviewers did not see, or only in part.
type OmittedFile struct {
	Path   string `json:"path"`
	Reason string `json:"reason"`
}

func (s *Server) handleReviewCallback(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeJSON(w, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
		return
	}
	if strings.TrimSpace(s.cfg.ReviewCallbackSecret) == "" {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "review_callback_unconfigured"})
		return
	}
	if s.cfg.ReviewSigners.Count() == 0 {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "review_signers_unconfigured"})
		return
	}
	if s.cfg.GitHub == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "github_client_unconfigured"})
		return
	}

	body, err := io.ReadAll(io.LimitReader(r.Body, MaxReviewCallbackBodyBytes+1))
	if err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "read_body_failed"})
		return
	}
	if len(body) > MaxReviewCallbackBodyBytes {
		writeJSON(w, http.StatusRequestEntityTooLarge, map[string]string{"error": "payload_too_large"})
		return
	}

	tsHeader := strings.TrimSpace(r.Header.Get(HeaderAppTimestamp))
	sigHeader := strings.TrimSpace(r.Header.Get(HeaderAppSignature))
	if !s.verifyCallbackTimestamp(tsHeader) {
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "invalid_or_expired_timestamp"})
		return
	}
	if !VerifyAppServiceSignature(strings.TrimSpace(s.cfg.ReviewCallbackSecret), r.Method, r.URL.Path, tsHeader, body, sigHeader) {
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "invalid_signature"})
		return
	}

	var payload ReviewCallbackPayload
	if err := json.Unmarshal(body, &payload); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	if payload.Schema != "" && payload.Schema != ReviewCallbackSchema {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "unsupported_schema"})
		return
	}
	payload.Owner = strings.TrimSpace(payload.Owner)
	payload.Repo = strings.TrimSpace(payload.Repo)
	if payload.Owner == "" || payload.Repo == "" || payload.InstallationID <= 0 || !gitrev.IsSHA40(payload.HeadSHA) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_review_target"})
		return
	}

	var (
		checkReq  CheckRunRequest
		completed bool // the payload carries a verified review
	)
	if strings.TrimSpace(payload.Error) != "" && payload.ReviewRecord.Signature == "" {
		// Worker failed before producing a signed record: fail closed as `failure`
		// without trusting any unsigned verdict.
		// The check is built below, once the wait for the lock is over.
	} else {
		// Verify Ed25519 signature and schema invariants of dc.ReviewRecord fail-closed.
		if err := payload.ReviewRecord.Validate(); err != nil {
			writeJSON(w, http.StatusUnprocessableEntity, map[string]string{"error": "invalid_review_record"})
			return
		}
		if err := payload.ReviewRecord.VerifySignature(s.cfg.ReviewSigners); err != nil {
			writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "untrusted_review_attestation"})
			return
		}
		if strings.TrimSpace(payload.Redaction) != "dcredact" {
			writeJSON(w, http.StatusUnprocessableEntity, map[string]string{"error": "dcredact_redaction_required"})
			return
		}
		if !reviewRecordMatchesCommits(payload.ReviewRecord, payload.BaseSHA, payload.HeadSHA) {
			writeJSON(w, http.StatusUnprocessableEntity, map[string]string{"error": "review_record_commit_mismatch"})
			return
		}
		completed = true
	}

	// If this server dispatched the review, the check has to be the one opened
	// for it: the payload's check_run_id is not covered by the record.
	pending := s.reviews.get(payload.CheckRunID)
	if pending != nil && (pending.headSHA != payload.HeadSHA || pending.installationID != payload.InstallationID ||
		!strings.EqualFold(pending.owner+"/"+pending.repo, payload.Owner+"/"+payload.Repo)) {
		writeJSON(w, http.StatusUnprocessableEntity, map[string]string{"error": "review_target_mismatch"})
		return
	}

	// A worker that does not know last_reviewed_sha may still have read only the
	// slices since that commit. And if this server does not know what was asked
	// for, as after a restart, it cannot tell either.
	scopeKnown := pending != nil && strings.TrimSpace(payload.IncrementalFromSHA) == pending.lastReviewedSHA

	// Retries can outlast the server's usual write timeout. The error is for
	// writers that have no deadline, as in tests. Twice the bound, because the
	// watchdog may be writing to the same check first.
	_ = http.NewResponseController(w).SetWriteDeadline(time.Now().Add(2 * reviewCallbackTimeout))
	if pending != nil {
		pending.mu.Lock()
		defer pending.mu.Unlock()
	}
	// A second worker can fail on a job that another one has finished. That must
	// not take the verified result off the check, or let it be paid for again.
	if !completed && payload.CheckRunID > 0 && s.reviewed.Seen(reviewCheckKey(payload)) {
		writeJSON(w, http.StatusOK, map[string]any{"status": "already_completed", "check_run_id": payload.CheckRunID})
		return
	}
	// Not the request's context: a relay that stops waiting must not leave a
	// finished review half published.
	ctx, cancel := context.WithTimeout(s.baseCtx, reviewCallbackTimeout)
	defer cancel()

	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, payload.InstallationID, payload.Repo)
	if err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": "github_token_failed"})
		return
	}

	if completed {
		placed, unplaced := placeableFindings(payload.ReviewRecord)
		inline, inlined := s.postInlineReview(ctx, installToken, payload, scopeKnown, placed)
		checkReq = buildCompletedManviReviewCheckRun(s.newReviewCleaner(ctx), payload, reviewScopeLine(payload, pending), placed, unplaced, inline, inlined)
	} else {
		checkReq = buildFailedManviReviewCheckRun(s.newReviewCleaner(ctx), payload.HeadSHA, payload.Error)
	}

	var resp *CheckRunResponse
	if payload.CheckRunID > 0 {
		// GitHub adds annotations to those a check already has, so a result that
		// is delivered again must not bring them again.
		key := reviewResultKey(payload)
		annotates := len(checkReq.Output.Annotations) > 0
		if annotates && s.annotated.SeenOrRecord(key) {
			checkReq.Output.Annotations, annotates = nil, false
		}
		resp, err = s.cfg.GitHub.UpdateCheckRun(ctx, installToken, payload.Owner, payload.Repo, payload.CheckRunID, checkReq)
		if errors.Is(err, errAnnotationsNotConfirmed) {
			s.logger().Warn("review check completed, but its annotations may be missing", "owner", payload.Owner, "repo", payload.Repo, "check_run_id", payload.CheckRunID, "error", err)
			err = nil
		} else if err != nil && annotates {
			s.annotated.Remove(key)
		}
	} else {
		resp, err = s.cfg.GitHub.CreateCheckRun(ctx, installToken, payload.Owner, payload.Repo, checkReq)
	}
	if err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": "github_check_run_update_failed"})
		return
	}

	dispatchKey := reviewDispatchKey(payload.InstallationID, payload.Owner, payload.Repo, payload.PullNumber, payload.BaseSHA, payload.HeadSHA)
	if completed {
		if payload.CheckRunID > 0 {
			s.reviewed.SeenOrRecord(reviewCheckKey(payload))
		}
		if payload.PullNumber > 0 {
			key := prKey{
				installationID: payload.InstallationID,
				repo:           strings.ToLower(payload.Owner + "/" + payload.Repo),
				number:         payload.PullNumber,
			}
			if !reviewIsClean(payload.ReviewRecord) {
				// A review that starts from here would not see the open findings,
				// or code that no valid review has read, and pass. So the next one
				// is a full review.
				s.lastReviewed.forget(key)
			} else if scopeKnown && reviewIsWhole(payload) && len(payload.FilesReviewed) > 0 && containsAll(payload.FilesReviewed, pending.changedFiles) {
				// The next review starts from here, so only when nothing was left out.
				s.lastReviewed.advance(key, pending.dispatchKey, reviewedHead{sha: payload.HeadSHA, baseRef: pending.baseRef})
			}
		}
		// Also after a restart or a timeout, both of which forgot it.
		s.dispatched.SeenOrRecord(dispatchKey)
	} else {
		s.dispatched.Remove(dispatchKey)
	}
	// Last: a callback that finds no pending review waits for nothing, so it has
	// to see what is recorded above.
	if pending != nil {
		pending.done = true
		s.reviews.remove(pending)
	}

	outID := payload.CheckRunID
	if resp != nil && resp.ID > 0 {
		outID = resp.ID
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"status":       "updated",
		"check_run_id": outID,
		"conclusion":   checkReq.Conclusion,
	})
}

// reviewQuorum says whether enough independent reviewers took part in a review.
// The triage step is not one of them.
type reviewQuorum struct {
	isolated         bool // the isolation probe passed
	completed, total int
}

func quorumOf(rec dc.ReviewRecord) reviewQuorum {
	q := reviewQuorum{isolated: rec.Isolation.Probe == dc.IsolationPassed}
	for _, run := range rec.Reviewers {
		if run.Persona == prgate.ManviTriagePersona {
			continue
		}
		q.total++
		if run.Status == dc.ReviewerCompleted {
			q.completed++
		}
	}
	return q
}

func (q reviewQuorum) enough() bool { return q.completed >= dc.MinIndependentReviewers }

// met reports whether the review counts at all. One that does not may neither
// pass the check, nor resolve a thread, nor be where the next review starts.
func (q reviewQuorum) met() bool { return q.isolated && q.enough() }

// reviewIsWhole reports whether the review counts, every reviewer finished, the
// worker reported no error and nothing was left out. Otherwise findings may be
// missing, although the record is signed.
func reviewIsWhole(payload ReviewCallbackPayload) bool {
	return strings.TrimSpace(payload.Error) == "" && quorumOf(payload.ReviewRecord).met() &&
		prgate.ReviewersFinished(payload.ReviewRecord.Reviewers) &&
		len(payload.FilesOmitted) == 0 && len(payload.FilesSkipped) == 0 &&
		payload.FindingsOverCap == 0 && payload.ReviewersAtCap == 0
}

// reviewIsClean reports whether a review counts and passed with no open blocker
// or major finding.
func reviewIsClean(rec dc.ReviewRecord) bool {
	blockers, majors := openBlockersAndMajors(rec)
	return rec.Verdict == dc.VerdictPassed && blockers == 0 && majors == 0 && quorumOf(rec).met()
}

func openBlockersAndMajors(rec dc.ReviewRecord) (blockers, majors int) {
	for _, f := range rec.Findings {
		if f.Resolution != dc.ResolutionOpen {
			continue
		}
		switch f.Severity {
		case dc.SeverityBlocker:
			blockers++
		case dc.SeverityMajor:
			majors++
		}
	}
	return blockers, majors
}

func containsAll(have, want []string) bool {
	return !slices.ContainsFunc(want, func(s string) bool { return !slices.Contains(have, s) })
}

// reviewScopeLine says in the check that a review was incremental and from which
// commit, or that its result does not cover what was asked for. It is empty for a
// full review.
func reviewScopeLine(payload ReviewCallbackPayload, pending *pendingReview) string {
	describe := func(from string) string {
		if from == "" {
			return "the whole pull request"
		}
		return "incremental, only the changes since `" + sanitizeCode(from) + "`"
	}
	reported := strings.TrimSpace(payload.IncrementalFromSHA)
	if pending != nil && pending.lastReviewedSHA != reported {
		return "- **Scope:** uncertain. Asked for: " + describe(pending.lastReviewedSHA) + ". Reported: " + describe(reported) + ".\n"
	}
	if reported == "" {
		return ""
	}
	return "- **Scope:** " + describe(reported) + "\n"
}

func (s *Server) verifyCallbackTimestamp(tsHeader string) bool {
	if tsHeader == "" {
		return false
	}
	unixSec, err := strconv.ParseInt(tsHeader, 10, 64)
	if err != nil || unixSec <= 0 {
		return false
	}
	nowFn := s.cfg.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	diff := nowFn().Sub(time.Unix(unixSec, 0))
	if diff < 0 {
		diff = -diff
	}
	return diff <= DefaultReviewCallbackMaxSkew
}

func buildInProgressManviReviewCheckRun(headSHA string) CheckRunRequest {
	return CheckRunRequest{
		Name:    ManviReviewCheckRunName,
		HeadSHA: headSHA,
		Status:  "in_progress",
		Output: CheckRunOutput{
			Title: "DevCouncil Manvi Review: queued for agentic review",
			Summary: progressSummary(workingProgress(headSHA, prgate.StageAgent, prgate.StagePublish),
				"Metered Manvi PR review (`work.review.pr`) has been dispatched via `gitpulse-relay` and is in progress."),
		},
	}
}

// buildSkippedManviReviewCheckRun says why a review the installation pays for
// was not started. reason must be fixed text.
func buildSkippedManviReviewCheckRun(headSHA, reason string) CheckRunRequest {
	return CheckRunRequest{
		Name:       ManviReviewCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure",
		Output: CheckRunOutput{
			Title: "DevCouncil Manvi Review: not started (failing closed)",
			Summary: "### DevCouncil Manvi PR Review\n\n- **Outcome:** `failure`\n- **Detail:** " + reason +
				" No reviewer ran and no review budget was spent. Push again, or close and reopen the pull request, to try again.",
		},
	}
}

// buildDraftManviReviewCheckRun says that the paid review waits for the draft
// to be marked ready. It does not pass: a required check that did would let the
// pull request merge unreviewed if the event that marks it ready never came.
func buildDraftManviReviewCheckRun(headSHA string) CheckRunRequest {
	return CheckRunRequest{
		Name:       ManviReviewCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "action_required",
		Output: CheckRunOutput{
			Title: "DevCouncil Manvi Review: waiting for this draft to be ready",
			Summary: "### DevCouncil Manvi PR Review\n\n- **Outcome:** `action_required`\n- **Detail:** This pull request is a draft." +
				" No reviewer ran and no review budget was spent. Mark it ready for review to start the review.",
		},
	}
}

func buildFailedManviReviewCheckRun(clean *reviewCleaner, headSHA, errMsg string) CheckRunRequest {
	detail := clean.line(errMsg, 240)
	if detail == "" {
		detail = "Metered Manvi PR review could not be completed; failing closed."
	}
	return CheckRunRequest{
		Name:       ManviReviewCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure",
		Output: CheckRunOutput{
			Title:   "DevCouncil Manvi Review: failed (failing closed)",
			Summary: "### DevCouncil Manvi PR Review\n\n- **Outcome:** `failure`\n- **Detail:** " + detail,
		},
	}
}

// buildCompletedManviReviewCheckRun renders a verified review. scope comes from
// reviewScopeLine, placed and unplaced from placeableFindings. The placed findings
// become annotations unless inlined says they are on the pull request as review
// comments.
func buildCompletedManviReviewCheckRun(clean *reviewCleaner, payload ReviewCallbackPayload, scope string, placed []PRReviewComment, unplaced int, inline inlineReviewResult, inlined bool) CheckRunRequest {
	rec := payload.ReviewRecord
	openBlockers, openMajors := openBlockersAndMajors(rec)
	quorum := quorumOf(rec)
	whole := reviewIsWhole(payload)
	probe := sanitizeCode(string(rec.Isolation.Probe))
	isolationDetail := clean.line(rec.Isolation.Detail, 240)

	conclusion := "failure"
	if rec.Verdict == dc.VerdictPassed && openBlockers == 0 && strings.TrimSpace(payload.Error) == "" && quorum.met() {
		if whole {
			conclusion = "success"
		} else {
			conclusion = "action_required"
		}
	}

	title := fmt.Sprintf("DevCouncil Manvi Review: %s (%d finding(s))", conclusion, len(rec.Findings))
	if conclusion == "success" {
		title = fmt.Sprintf("DevCouncil Manvi Review: passed (%d of %d reviewer(s) completed)", quorum.completed, quorum.total)
	} else if conclusion == "action_required" {
		title = fmt.Sprintf("DevCouncil Manvi Review: action required (incomplete coverage; %d of %d reviewer(s) completed)", quorum.completed, quorum.total)
	} else if openBlockers > 0 {
		title = fmt.Sprintf("DevCouncil Manvi Review: blocked (%d blocker finding(s))", openBlockers)
	} else if !quorum.isolated && !quorum.enough() {
		title = fmt.Sprintf("DevCouncil Manvi Review: failed (isolation %s; %d of %d reviewer(s) completed, need %d)", probe, quorum.completed, quorum.total, dc.MinIndependentReviewers)
	} else if !quorum.isolated {
		title = fmt.Sprintf("DevCouncil Manvi Review: failed (isolation probe %s)", probe)
	} else if !quorum.enough() {
		title = fmt.Sprintf("DevCouncil Manvi Review: failed (%d of %d reviewer(s) completed; need at least %d)", quorum.completed, quorum.total, dc.MinIndependentReviewers)
	}

	var b strings.Builder
	b.WriteString("### DevCouncil Manvi PR Review\n\n")
	verdictLabel, recommendationLabel, summaryLabel := "Verdict", "Recommendation", "Summary"
	if !quorum.met() {
		// The record can say passed all the same. That is not an outcome here.
		var gateFailures []string
		if !quorum.isolated {
			reason := fmt.Sprintf("isolation probe `%s` did not pass", probe)
			if isolationDetail != "" {
				reason += " (" + isolationDetail + ")"
			}
			gateFailures = append(gateFailures, reason)
		}
		if !quorum.enough() {
			gateFailures = append(gateFailures, fmt.Sprintf("reviewer quorum not met: %d of %d completed (minimum %d independent reviewers required)", quorum.completed, quorum.total, dc.MinIndependentReviewers))
		}
		fmt.Fprintf(&b, "- **Gate failure:** this review does not count: %s\n", strings.Join(gateFailures, "; "))
		verdictLabel, recommendationLabel, summaryLabel = "Reported verdict (does not count)", "Reported recommendation (does not count)", "Reported summary (does not count)"
	}
	fmt.Fprintf(&b, "- **%s:** `%s`\n", verdictLabel, sanitizeCode(string(rec.Verdict)))
	if recStr := sanitizeCode(payload.VerdictRecommendation); recStr != "" {
		fmt.Fprintf(&b, "- **%s:** `%s`\n", recommendationLabel, recStr)
	}
	b.WriteString(scope)
	fmt.Fprintf(&b, "- **Reviewers:** %d of %d completed (minimum %d)\n", quorum.completed, quorum.total, dc.MinIndependentReviewers)
	if isolationDetail != "" {
		fmt.Fprintf(&b, "- **Isolation:** `%s` (%s)\n", probe, isolationDetail)
	} else {
		fmt.Fprintf(&b, "- **Isolation:** `%s`\n", probe)
	}
	fmt.Fprintf(&b, "- **Findings:** %d total (%d open blocker, %d open major)\n", len(rec.Findings), openBlockers, openMajors)
	fmt.Fprintf(&b, "- **Attestation key:** `%s` (verified)\n", sanitizeCode(rec.KeyID))
	fmt.Fprintf(&b, "- **Redaction:** `%s`\n", sanitizeCode(payload.Redaction))

	if inlined {
		fmt.Fprintf(&b, "- **Inline comments:** %d posted, %d already open on this pull request", inline.posted, inline.alreadyOpen)
		if inline.omitted > 0 {
			fmt.Fprintf(&b, ", %d left out (limit of %d, or a path that cannot be shown)", inline.omitted, MaxPullRequestReviewComments)
		}
		b.WriteString("\n")
	}
	if unplaced > 0 {
		fmt.Fprintf(&b, "- **Without a line:** %d open finding(s) name no line, so they are only listed here\n", unplaced)
	}

	// Coverage comes before findings and the unbounded narrative summary so
	// enforceMaxSummaryBytes never truncates coverage disclosures, and reports
	// counts only so FilesOmitted/FilesSkipped cannot leak secret-named paths.
	b.WriteString("\n#### Coverage\n\n")
	if !whole {
		b.WriteString("- **Coverage:** incomplete; findings may be missing and human review is needed\n")
	}
	if !prgate.ReviewersFinished(rec.Reviewers) {
		b.WriteString("- **Reviewer completion:** not every reviewer run completed, so this review is incomplete\n")
	}
	if payload.FindingsOverCap > 0 || payload.ReviewersAtCap > 0 {
		fmt.Fprintf(&b, "- **Over the limit:** %d finding(s) were left out and %d reviewer(s) reached the limit, so findings may be missing\n",
			max(payload.FindingsOverCap, 0), max(payload.ReviewersAtCap, 0))
	}
	fmt.Fprintf(&b, "- **Files:** %d reviewed, %d not reviewed or only in part\n",
		len(payload.FilesReviewed), len(payload.FilesOmitted)+len(payload.FilesSkipped))

	if len(rec.Findings) > 0 {
		b.WriteString("\n#### Findings\n\n")
		for i, f := range sortedFindings(rec.Findings) {
			if i == maxReviewFindingsListed {
				fmt.Fprintf(&b, "\n_%d more finding(s) are not listed here._\n", len(rec.Findings)-i)
				break
			}
			loc := ""
			if strings.TrimSpace(f.Location) != "" {
				loc = " (`" + strings.ReplaceAll(sanitizeAnnotationText(f.Location), "`", "'") + "`)"
			}
			fmt.Fprintf(&b, "- **[%s/%s]**%s %s\n",
				sanitizeCode(string(f.Severity)),
				sanitizeCode(string(f.Resolution)),
				loc,
				clean.finding(f.Summary, 240),
			)
		}
	}

	// Last, because an oversized summary loses its end and this part is the only
	// one the signature does not cover.
	if summary := clean.markdown(payload.Summary, maxReviewSummaryBytes); summary != "" {
		fmt.Fprintf(&b, "\n#### %s\n\n", summaryLabel)
		b.WriteString(summary)
		b.WriteString("\n")
	}

	req := CheckRunRequest{
		Name:       ManviReviewCheckRunName,
		HeadSHA:    payload.HeadSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:   title,
			Summary: enforceMaxSummaryBytes(b.String()),
		},
	}
	if !inlined {
		annotated := make([]PRReviewComment, len(placed))
		for i, f := range placed {
			f.Body = clean.finding(f.Body, maxReviewAnnotationBytes)
			annotated[i] = f
		}
		appendReviewCommentAnnotations(&req, annotated)
	}
	return req
}
