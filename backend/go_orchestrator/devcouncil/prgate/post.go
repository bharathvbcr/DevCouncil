package prgate

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// MetaSchemaVersion is the JSON schema identifier for pr-gate-meta.json.
	MetaSchemaVersion = "devcouncil.pr_gate_meta/v1"

	// Artifact size caps enforced before parsing untrusted/downloaded files.
	MaxMetaBytes             int64 = 65536
	MaxReportJSONBytes       int64 = 2097152
	MaxMarkdownArtifactBytes int64 = 65535 // strictly < 65536
	MaxReviewArtifactBytes   int64 = 2097152
	MaxReviewStatusBytes     int64 = 65536
)

// PRReviewStatus is the dedicated `devcouncil.pr_review_status/v1` status
// manifest written by `manvi-review` runs and validated before publishing the
// `devcouncil/manvi-review` commit status.
type PRReviewStatus struct {
	Schema            string `json:"schema"`
	HeadSHA           string `json:"head_sha"`
	Outcome           string `json:"outcome"`
	StatusState       string `json:"status_state"`
	StatusDescription string `json:"status_description"`
}

// MarshalReviewStatus renders a deterministic `devcouncil.pr_review_status/v1` JSON payload.
func MarshalReviewStatus(s PRReviewStatus) ([]byte, error) {
	if s.Schema == "" {
		s.Schema = ReviewStatusSchemaVersion
	}
	b, err := json.MarshalIndent(s, "", "  ")
	if err != nil {
		return nil, err
	}
	return append(b, '\n'), nil
}

// PRMeta is the canonical `devcouncil.pr_gate_meta/v1` metadata artifact
// written by the trusted analysis job and validated by the post job.
type PRMeta struct {
	Schema     string `json:"schema"`
	PRNumber   int    `json:"pr_number"`
	HeadSHA    string `json:"head_sha"`
	BaseSHA    string `json:"base_sha"`
	HeadRepoID int64  `json:"head_repo_id"`
	BaseRepoID int64  `json:"base_repo_id"`
}

// MarshalMeta renders a deterministic `devcouncil.pr_gate_meta/v1` JSON payload.
func MarshalMeta(m PRMeta) ([]byte, error) {
	if m.Schema == "" {
		m.Schema = MetaSchemaVersion
	}
	b, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		return nil, err
	}
	return append(b, '\n'), nil
}

// PostClient is the minimal GitHub API surface required by ValidateAndPostArtifacts.
type PostClient interface {
	GetPullRequest(ctx context.Context, owner, repo string, prNumber int) (*PullRequestInfo, error)
	CreateCommitStatus(ctx context.Context, owner, repo, sha, state, description string) error
	CreateCommitStatusWithContext(ctx context.Context, owner, repo, sha, statusContext, state, description string) error
	UpsertStickyComment(ctx context.Context, owner, repo string, prNumber int, body string) (int64, bool, error)
	CreatePullRequestReview(ctx context.Context, owner, repo string, prNumber int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error)
}

// PostConfig holds the inputs for ValidateAndPostArtifacts.
type PostConfig struct {
	ArtifactsDir          string
	Owner                 string
	Repo                  string
	BaseRepoID            int64
	WorkflowRunHeadSHA    string
	WorkflowRunHeadRepoID int64
	AnalysisResult        string
	ManviReviewEnabled    bool
	Scrubber              *redact.Scrubber
}

// ManviReviewArtifact is the bounded subset of `manvi review --json`
// (`serve.PRReviewResult`) consumed when publishing inline pull request reviews.
type ManviReviewArtifact struct {
	ReviewedHeadSHA string `json:"reviewed_head_sha,omitempty"`
	Summary         string `json:"summary,omitempty"`
	Comments        []struct {
		Path     string `json:"path"`
		Line     int    `json:"line"`
		Side     string `json:"side,omitempty"`
		Severity string `json:"severity,omitempty"`
		Persona  string `json:"persona,omitempty"`
		Body     string `json:"body"`
	} `json:"comments,omitempty"`
}

// ParseManviReviewArtifact parses a `manvi review --json` artifact and constructs
// a PullRequestReviewRequest anchored to commitID.
func ParseManviReviewArtifact(raw []byte, commitID string) (PullRequestReviewRequest, string, error) {
	if !isJSONObject(raw) {
		return PullRequestReviewRequest{}, "", errors.New("malformed pr-review.json")
	}
	var art ManviReviewArtifact
	if err := json.Unmarshal(raw, &art); err != nil {
		return PullRequestReviewRequest{}, "", fmt.Errorf("malformed pr-review.json: %w", err)
	}
	comments := make([]PullRequestReviewComment, 0, len(art.Comments))
	for _, c := range art.Comments {
		body := strings.TrimSpace(c.Body)
		if c.Persona != "" || c.Severity != "" {
			prefix := strings.TrimSpace(strings.Trim(fmt.Sprintf("[%s %s]", c.Severity, c.Persona), " "))
			if prefix != "[]" && !strings.HasPrefix(body, "[") {
				body = prefix + " " + body
			}
		}
		comments = append(comments, PullRequestReviewComment{
			Path: c.Path,
			Line: c.Line,
			Side: c.Side,
			Body: body,
		})
	}
	return PullRequestReviewRequest{
		CommitID: commitID,
		Body:     strings.TrimSpace(art.Summary),
		Event:    "COMMENT",
		Comments: comments,
	}, strings.TrimSpace(art.ReviewedHeadSHA), nil
}

var (
	errArtifactMissingOrSymlink = errors.New("artifact missing or not a regular file")
	errArtifactOversized        = errors.New("artifact exceeded size cap")
)

// ReadRegularFileBounded reads a regular, non-symlink file up to maxBytes.
// It uses Lstat + open + f.Stat + SameFile to reject symlinks and TOCTOU swaps.
func ReadRegularFileBounded(path string, maxBytes int64) ([]byte, error) {
	linfo, err := os.Lstat(path)
	if err != nil {
		return nil, fmt.Errorf("%w: %v", errArtifactMissingOrSymlink, err)
	}
	if linfo.Mode()&os.ModeSymlink != 0 || !linfo.Mode().IsRegular() {
		return nil, errArtifactMissingOrSymlink
	}
	if linfo.Size() > maxBytes {
		return nil, errArtifactOversized
	}
	f, err := os.Open(path)
	if err != nil {
		return nil, fmt.Errorf("%w: %v", errArtifactMissingOrSymlink, err)
	}
	defer f.Close()

	finfo, err := f.Stat()
	if err != nil {
		return nil, fmt.Errorf("%w: %v", errArtifactMissingOrSymlink, err)
	}
	if !finfo.Mode().IsRegular() || !os.SameFile(linfo, finfo) {
		return nil, errArtifactMissingOrSymlink
	}
	if finfo.Size() > maxBytes {
		return nil, errArtifactOversized
	}

	data, err := io.ReadAll(io.LimitReader(f, maxBytes+1))
	if err != nil {
		return nil, err
	}
	if int64(len(data)) > maxBytes {
		return nil, errArtifactOversized
	}
	return data, nil
}

// ValidateAndPostArtifacts validates the downloaded PR Gate artifacts in
// cfg.ArtifactsDir, cross-checks the live GitHub pull request, and posts the
// `devcouncil/pr-gate` commit status and bot-authored sticky PR comment.
//
// On any missing, symlinked, oversized, malformed, mismatched, or stale
// artifact, it fails closed by posting an `error` commit status on
// cfg.WorkflowRunHeadSHA before returning an error.
func ValidateAndPostArtifacts(ctx context.Context, client PostClient, cfg PostConfig) error {
	if client == nil {
		return errors.New("devcouncil pr-gate: GitHub client is nil")
	}
	if strings.TrimSpace(cfg.Owner) == "" || strings.TrimSpace(cfg.Repo) == "" {
		return errors.New("devcouncil pr-gate: owner and repo are required")
	}
	if !gitrev.IsSHA40(cfg.WorkflowRunHeadSHA) {
		return errors.New("devcouncil pr-gate: invalid workflow_run.head_sha")
	}

	reviewStatusPath := filepath.Join(cfg.ArtifactsDir, "pr-review-status.json")
	reviewPath := filepath.Join(cfg.ArtifactsDir, "pr-review.json")
	_, reviewStatusStatErr := os.Lstat(reviewStatusPath)
	hasReviewStatusFile := reviewStatusStatErr == nil
	reviewStatusInspectErr := reviewStatusStatErr != nil && !errors.Is(reviewStatusStatErr, os.ErrNotExist)
	_, reviewStatErr := os.Lstat(reviewPath)
	hasReviewFile := reviewStatErr == nil
	reviewInspectErr := reviewStatErr != nil && !errors.Is(reviewStatErr, os.ErrNotExist)
	wantReviewStatus := cfg.ManviReviewEnabled || hasReviewStatusFile || reviewStatusInspectErr || hasReviewFile || reviewInspectErr

	failClosed := func(desc string) error {
		statusErr := client.CreateCommitStatus(ctx, cfg.Owner, cfg.Repo, cfg.WorkflowRunHeadSHA, "error", desc)
		var reviewStatusErr error
		if wantReviewStatus {
			reviewStatusErr = client.CreateCommitStatusWithContext(ctx, cfg.Owner, cfg.Repo, cfg.WorkflowRunHeadSHA, ManviReviewStatusContext, "error", desc)
		}
		if statusErr != nil || reviewStatusErr != nil {
			return fmt.Errorf("%s (also failed to post error status: %w)", desc, errors.Join(statusErr, reviewStatusErr))
		}
		return errors.New(desc)
	}
	failClosedReview := func(desc string) error {
		statusErr := client.CreateCommitStatusWithContext(ctx, cfg.Owner, cfg.Repo, cfg.WorkflowRunHeadSHA, ManviReviewStatusContext, "error", desc)
		if statusErr != nil {
			return fmt.Errorf("%s (also failed to post manvi-review error status: %w)", desc, statusErr)
		}
		return errors.New(desc)
	}

	metaPath := filepath.Join(cfg.ArtifactsDir, "pr-gate-meta.json")
	jsonPath := filepath.Join(cfg.ArtifactsDir, "pr-gate.json")
	mdPath := filepath.Join(cfg.ArtifactsDir, "pr-gate.md")

	metaBytes, err := ReadRegularFileBounded(metaPath, MaxMetaBytes)
	if err != nil {
		if errors.Is(err, errArtifactOversized) {
			return failClosed("devcouncil pr-gate: report artifact exceeded size cap")
		}
		return failClosed("devcouncil pr-gate: analysis failed before producing required artifacts")
	}
	jsonBytes, err := ReadRegularFileBounded(jsonPath, MaxReportJSONBytes)
	if err != nil {
		if errors.Is(err, errArtifactOversized) {
			return failClosed("devcouncil pr-gate: report artifact exceeded size cap")
		}
		return failClosed("devcouncil pr-gate: analysis failed before producing required artifacts")
	}
	mdBytes, err := ReadRegularFileBounded(mdPath, MaxMarkdownArtifactBytes)
	if err != nil {
		if errors.Is(err, errArtifactOversized) {
			return failClosed("devcouncil pr-gate: report artifact exceeded size cap")
		}
		return failClosed("devcouncil pr-gate: analysis failed before producing required artifacts")
	}

	// Strictly validate pr-gate-meta.json.
	if !isJSONObject(metaBytes) {
		return failClosed("devcouncil pr-gate: malformed pr-gate-meta.json")
	}
	var meta PRMeta
	if err := json.Unmarshal(metaBytes, &meta); err != nil {
		return failClosed("devcouncil pr-gate: malformed pr-gate-meta.json")
	}
	if meta.Schema != MetaSchemaVersion {
		return failClosed("devcouncil pr-gate: invalid metadata schema")
	}
	if meta.PRNumber <= 0 {
		return failClosed("devcouncil pr-gate: invalid pr_number in metadata")
	}
	if !gitrev.IsSHA40(meta.HeadSHA) || meta.HeadSHA != cfg.WorkflowRunHeadSHA {
		return failClosed("devcouncil pr-gate: metadata head_sha does not match workflow_run head_sha")
	}
	if meta.HeadRepoID <= 0 || meta.BaseRepoID <= 0 ||
		meta.HeadRepoID != cfg.WorkflowRunHeadRepoID || meta.BaseRepoID != cfg.BaseRepoID {
		return failClosed("devcouncil pr-gate: metadata repo IDs do not match workflow_run")
	}

	// Strictly validate pr-gate.json.
	if !isJSONObject(jsonBytes) {
		return failClosed("devcouncil pr-gate: malformed pr-gate.json")
	}
	var rep struct {
		Schema            string `json:"schema"`
		HeadSHA           string `json:"head_sha"`
		Outcome           string `json:"outcome"`
		ShouldPost        *bool  `json:"should_post"`
		StatusState       string `json:"status_state"`
		StatusDescription string `json:"status_description"`
	}
	if err := json.Unmarshal(jsonBytes, &rep); err != nil {
		return failClosed("devcouncil pr-gate: malformed pr-gate.json")
	}
	if rep.Schema != SchemaVersion {
		return failClosed("devcouncil pr-gate: invalid report schema")
	}
	shouldPost := rep.ShouldPost != nil && *rep.ShouldPost
	if rep.Outcome == OutcomeSkipped || !shouldPost {
		return nil
	}
	if rep.HeadSHA != meta.HeadSHA {
		return failClosed("devcouncil pr-gate: report head_sha does not match metadata head_sha")
	}
	switch rep.StatusState {
	case "success", "failure", "error":
	default:
		return failClosed("devcouncil pr-gate: invalid status_state in report")
	}

	// Validate, SHA-check, and scrub optional Manvi review artifacts
	// (pr-review-status.json and pr-review.json) BEFORE posting the inline
	// pull request review or `devcouncil/manvi-review` commit status.
	var (
		reviewStatus         PRReviewStatus
		hasValidReviewStatus bool
		scrubbedReviewReq    *PullRequestReviewRequest
		reviewValidationErr  string
	)
	if wantReviewStatus {
		switch {
		case reviewStatusInspectErr:
			reviewValidationErr = "devcouncil manvi-review: unable to inspect review status artifact"
		case hasReviewStatusFile:
			rsBytes, err := ReadRegularFileBounded(reviewStatusPath, MaxReviewStatusBytes)
			if err != nil {
				if errors.Is(err, errArtifactOversized) {
					reviewValidationErr = "devcouncil manvi-review: review status artifact exceeded size cap"
				} else {
					reviewValidationErr = "devcouncil manvi-review: invalid review status artifact"
				}
			} else if !isJSONObject(rsBytes) {
				reviewValidationErr = "devcouncil manvi-review: malformed pr-review-status.json"
			} else {
				var rs PRReviewStatus
				if err := json.Unmarshal(rsBytes, &rs); err != nil {
					reviewValidationErr = "devcouncil manvi-review: malformed pr-review-status.json"
				} else if rs.Schema != ReviewStatusSchemaVersion {
					reviewValidationErr = "devcouncil manvi-review: invalid review status schema"
				} else if !gitrev.IsSHA40(rs.HeadSHA) || rs.HeadSHA != meta.HeadSHA {
					reviewValidationErr = "devcouncil manvi-review: review status head_sha does not match metadata head_sha"
				} else if rs.StatusState != "success" && rs.StatusState != "failure" && rs.StatusState != "error" {
					reviewValidationErr = "devcouncil manvi-review: invalid status_state in review status"
				} else if rs.Outcome != OutcomeSuccess && rs.Outcome != OutcomeFailure && rs.Outcome != OutcomeError {
					reviewValidationErr = "devcouncil manvi-review: invalid outcome in review status"
				} else {
					scrubbedDesc, scrubErr := cfg.Scrubber.Scrub(ctx, rs.StatusDescription)
					if scrubErr != nil {
						reviewValidationErr = "devcouncil manvi-review: review status egress scrubbing failed"
					} else {
						rs.StatusDescription = scrubbedDesc
						reviewStatus = rs
						hasValidReviewStatus = true
					}
				}
			}
		case cfg.ManviReviewEnabled:
			reviewValidationErr = "devcouncil manvi-review: missing pr-review-status.json"
		default:
			// pr-review.json present without pr-review-status.json.
			reviewStatus = PRReviewStatus{
				Schema:            ReviewStatusSchemaVersion,
				HeadSHA:           meta.HeadSHA,
				Outcome:           OutcomeSuccess,
				StatusState:       "success",
				StatusDescription: "devcouncil manvi-review: review completed",
			}
			hasValidReviewStatus = true
		}

		if reviewValidationErr == "" && (reviewStatus.StatusState == "success" || reviewStatus.StatusState == "failure") {
			switch {
			case reviewInspectErr:
				reviewValidationErr = "devcouncil manvi-review: unable to inspect review artifact"
			case !hasReviewFile:
				reviewValidationErr = "devcouncil manvi-review: missing pr-review.json"
			default:
				reviewBytes, err := ReadRegularFileBounded(reviewPath, MaxReviewArtifactBytes)
				if err != nil {
					if errors.Is(err, errArtifactOversized) {
						reviewValidationErr = "devcouncil manvi-review: review artifact exceeded size cap"
					} else {
						reviewValidationErr = "devcouncil manvi-review: invalid review artifact"
					}
				} else {
					reviewReq, reviewedHeadSHA, err := ParseManviReviewArtifact(reviewBytes, meta.HeadSHA)
					if err != nil {
						reviewValidationErr = "devcouncil manvi-review: malformed pr-review.json"
					} else if reviewedHeadSHA != "" && reviewedHeadSHA != meta.HeadSHA {
						reviewValidationErr = "devcouncil manvi-review: review artifact head_sha does not match metadata head_sha"
					} else {
						scrubbedReq, err := ScrubPullRequestReviewRequest(ctx, reviewReq, cfg.Scrubber)
						if err != nil {
							reviewValidationErr = "devcouncil manvi-review: review egress scrubbing failed"
						} else {
							scrubbedReviewReq = &scrubbedReq
						}
					}
				}
			}
		}
	}

	// Defense in depth: never post success if the analysis job itself did not
	// succeed, unless a valid pr-review-status.json records a non-success review
	// outcome that caused the analysis job to exit non-zero.
	reviewExplainsAnalysisFailure := hasValidReviewStatus && reviewStatus.StatusState != "success"
	if rep.StatusState == "success" && cfg.AnalysisResult != "success" && !reviewExplainsAnalysisFailure {
		return failClosed("devcouncil pr-gate: analysis job did not succeed")
	}

	// Verify pr-gate.md carries the sticky comment marker on line 1.
	mdText := string(mdBytes)
	firstLine := mdText
	if idx := strings.IndexByte(mdText, '\n'); idx >= 0 {
		firstLine = mdText[:idx]
	}
	if firstLine != StickyMarker {
		return failClosed("devcouncil pr-gate: invalid markdown report marker")
	}

	// Cross-check BOTH head_sha AND head.repo.id against the live GitHub PR API
	// so stale artifacts or cross-PR SHA reuse are rejected.
	live, err := client.GetPullRequest(ctx, cfg.Owner, cfg.Repo, meta.PRNumber)
	if err != nil {
		return failClosed("devcouncil pr-gate: failed to verify live pull request")
	}
	if !gitrev.IsSHA40(live.HeadSHA) || live.HeadSHA != meta.HeadSHA {
		return failClosed("devcouncil pr-gate: artifact head_sha does not match live PR head SHA")
	}
	if live.HeadRepoID != meta.HeadRepoID {
		return failClosed("devcouncil pr-gate: live PR head repo ID does not match metadata")
	}

	// Post or update the bot-authored sticky PR comment (both same-repo and fork PRs)
	// before posting the static gate commit status so any failure can fail closed.
	if _, _, err := client.UpsertStickyComment(ctx, cfg.Owner, cfg.Repo, meta.PRNumber, mdText); err != nil {
		return failClosed("devcouncil pr-gate: upsert sticky comment failed")
	}

	// Post static gate commit status on the verified PR head SHA.
	if err := client.CreateCommitStatus(ctx, cfg.Owner, cfg.Repo, meta.HeadSHA, rep.StatusState, rep.StatusDescription); err != nil {
		return fmt.Errorf("devcouncil pr-gate: post commit status: %w", err)
	}

	// Publish Manvi inline review and dedicated `devcouncil/manvi-review` commit
	// status last, failing closed to `error` on `devcouncil/manvi-review` on any
	// validation, scrubbing, or API error without overwriting `devcouncil/pr-gate`.
	if wantReviewStatus {
		if reviewValidationErr != "" {
			return failClosedReview(reviewValidationErr)
		}
		if (reviewStatus.StatusState == "success" || reviewStatus.StatusState == "failure") && scrubbedReviewReq != nil && (len(scrubbedReviewReq.Comments) > 0 || scrubbedReviewReq.Body != "") {
			if _, err := client.CreatePullRequestReview(ctx, cfg.Owner, cfg.Repo, meta.PRNumber, *scrubbedReviewReq); err != nil {
				return failClosedReview("devcouncil manvi-review: failed to post pull request review")
			}
		}
		if err := client.CreateCommitStatusWithContext(ctx, cfg.Owner, cfg.Repo, meta.HeadSHA, ManviReviewStatusContext, reviewStatus.StatusState, reviewStatus.StatusDescription); err != nil {
			return fmt.Errorf("devcouncil manvi-review: post commit status: %w", err)
		}
	}

	return nil
}

func isJSONObject(raw []byte) bool {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return false
	}
	var obj map[string]json.RawMessage
	return json.Unmarshal(trimmed, &obj) == nil && obj != nil
}
