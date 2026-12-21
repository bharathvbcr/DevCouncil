package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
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
	ReviewRecord          dc.ReviewRecord `json:"review_record"`
	Summary               string          `json:"summary,omitempty"`
	VerdictRecommendation string          `json:"verdict_recommendation,omitempty"`
	Redaction             string          `json:"redaction,omitempty"`
	Error                 string          `json:"error,omitempty"`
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

	var checkReq CheckRunRequest
	if strings.TrimSpace(payload.Error) != "" && payload.ReviewRecord.Signature == "" {
		// Worker failed before producing a signed record: fail closed as `failure`
		// without trusting any unsigned verdict.
		checkReq = buildFailedManviReviewCheckRun(payload.HeadSHA, payload.Error)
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
		checkReq = buildCompletedManviReviewCheckRun(payload)
	}

	ctx, cancel := context.WithTimeout(r.Context(), 30*time.Second)
	defer cancel()

	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, payload.InstallationID, payload.Repo)
	if err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": "github_token_failed"})
		return
	}

	var resp *CheckRunResponse
	if payload.CheckRunID > 0 {
		resp, err = s.cfg.GitHub.UpdateCheckRun(ctx, installToken, payload.Owner, payload.Repo, payload.CheckRunID, checkReq)
	} else {
		resp, err = s.cfg.GitHub.CreateCheckRun(ctx, installToken, payload.Owner, payload.Repo, checkReq)
	}
	if err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": "github_check_run_update_failed"})
		return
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
			Title:   "DevCouncil Manvi Review: queued for agentic review",
			Summary: "Metered Manvi PR review (`work.review.pr`) has been dispatched via `gitpulse-relay` and is in progress.",
		},
	}
}

func buildFailedManviReviewCheckRun(headSHA, errMsg string) CheckRunRequest {
	detail := sanitizeAnnotationText(errMsg)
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

func buildCompletedManviReviewCheckRun(payload ReviewCallbackPayload) CheckRunRequest {
	rec := payload.ReviewRecord
	openBlockers := 0
	openMajors := 0
	for _, f := range rec.Findings {
		if f.Resolution != dc.ResolutionOpen {
			continue
		}
		switch f.Severity {
		case dc.SeverityBlocker:
			openBlockers++
		case dc.SeverityMajor:
			openMajors++
		}
	}

	conclusion := "failure"
	if rec.Verdict == dc.VerdictPassed && openBlockers == 0 && strings.TrimSpace(payload.Error) == "" {
		conclusion = "success"
	}

	title := fmt.Sprintf("DevCouncil Manvi Review: %s (%d finding(s))", conclusion, len(rec.Findings))
	if conclusion == "success" {
		title = fmt.Sprintf("DevCouncil Manvi Review: passed (%d reviewer(s))", len(rec.Reviewers))
	} else if openBlockers > 0 {
		title = fmt.Sprintf("DevCouncil Manvi Review: blocked (%d blocker finding(s))", openBlockers)
	}

	var b strings.Builder
	b.WriteString("### DevCouncil Manvi PR Review\n\n")
	fmt.Fprintf(&b, "- **Verdict:** `%s`\n", sanitizeCode(string(rec.Verdict)))
	if recStr := sanitizeCode(payload.VerdictRecommendation); recStr != "" {
		fmt.Fprintf(&b, "- **Recommendation:** `%s`\n", recStr)
	}
	fmt.Fprintf(&b, "- **Reviewers:** %d\n", len(rec.Reviewers))
	fmt.Fprintf(&b, "- **Findings:** %d total (%d open blocker, %d open major)\n", len(rec.Findings), openBlockers, openMajors)
	fmt.Fprintf(&b, "- **Attestation key:** `%s` (verified)\n", sanitizeCode(rec.KeyID))
	fmt.Fprintf(&b, "- **Redaction:** `%s`\n", sanitizeCode(payload.Redaction))

	if summary := strings.TrimSpace(payload.Summary); summary != "" {
		b.WriteString("\n#### Summary\n\n")
		b.WriteString(summary)
		b.WriteString("\n")
	}

	if len(rec.Findings) > 0 {
		b.WriteString("\n#### Findings\n\n")
		limit := min(len(rec.Findings), 25)
		for i := 0; i < limit; i++ {
			f := rec.Findings[i]
			loc := ""
			if strings.TrimSpace(f.Location) != "" {
				loc = " (`" + sanitizeAnnotationText(f.Location) + "`)"
			}
			fmt.Fprintf(&b, "- **[%s/%s]**%s %s\n",
				sanitizeCode(string(f.Severity)),
				sanitizeCode(string(f.Resolution)),
				loc,
				sanitizeAnnotationText(f.Summary),
			)
		}
	}

	return CheckRunRequest{
		Name:       ManviReviewCheckRunName,
		HeadSHA:    payload.HeadSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:   title,
			Summary: enforceMaxSummaryBytes(b.String()),
		},
	}
}
