package prgate

import (
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// MetaSchemaVersion is the JSON schema identifier for pr-gate-meta.json.
	MetaSchemaVersion = "devcouncil.pr_gate_meta/v1"

	// ReviewSchemaVersion is the JSON schema identifier for pr-review.json.
	ReviewSchemaVersion = "devcouncil.pr_review/v1"

	// Artifact size caps enforced before parsing untrusted/downloaded files.
	MaxMetaBytes             int64 = 65536
	MaxReportJSONBytes       int64 = 2097152
	MaxMarkdownArtifactBytes int64 = 65535 // strictly < 65536
	MaxReviewArtifactBytes   int64 = 2097152
)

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
	// Superseded is set if the analysis found nothing left to review, and so made
	// no artifacts. It can only lead to an `error` status.
	Superseded bool
	Scrubber   *redact.Scrubber
	// Warn reports a problem that does not change the result. It may be nil.
	Warn func(msg string)
}

// PRReviewComment is one inline review comment inside a `devcouncil.pr_review/v1`
// artifact. Manvi's Action emits the core fields (path, line, side, body);
// DevCouncil's CLI workflow may also include optional finding metadata for
// rendering, deduplication, and suggestion blocks.
type PRReviewComment struct {
	Path           string `json:"path"`
	Line           int    `json:"line"`
	Side           string `json:"side,omitempty"`
	Body           string `json:"body"`
	Severity       string `json:"severity,omitempty"`
	Persona        string `json:"persona,omitempty"`
	Category       string `json:"category,omitempty"`
	Confidence     string `json:"confidence,omitempty"`
	Quote          string `json:"quote,omitempty"`
	SuggestedPatch string `json:"suggested_patch,omitempty"`
}

// PRReviewArtifact is the canonical `devcouncil.pr_review/v1` pull request
// review artifact written by both Manvi's Action and DevCouncil's CLI workflow
// and validated by the post job.
type PRReviewArtifact struct {
	Schema   string            `json:"schema"`
	HeadSHA  string            `json:"head_sha"`
	Event    string            `json:"event"`
	Body     string            `json:"body"`
	Comments []PRReviewComment `json:"comments"`

	// Optional DevCouncil metadata preserved when emitted by the CLI workflow
	// for incremental thread reconciliation and completeness checks.
	IncrementalFromSHA string          `json:"incremental_from_sha,omitempty"`
	FilesReviewed      []string        `json:"files_reviewed,omitempty"`
	UnanchoredFindings json.RawMessage `json:"unanchored_findings,omitempty"`
	ReviewRecord       json.RawMessage `json:"review_record,omitempty"`
	FilesOmitted       json.RawMessage `json:"files_omitted,omitempty"`
	FilesSkipped       json.RawMessage `json:"files_skipped,omitempty"`
	FindingsOverCap    json.RawMessage `json:"findings_over_cap,omitempty"`
	ReviewersAtCap     json.RawMessage `json:"reviewers_at_cap,omitempty"`
	Degraded           json.RawMessage `json:"degraded,omitempty"`
}

// MarshalPRReviewArtifact renders a deterministic `devcouncil.pr_review/v1` JSON
// payload. It adds no indentation and no HTML escapes: both could take a review
// that Manvi was allowed to send over MaxReviewArtifactBytes.
func MarshalPRReviewArtifact(art PRReviewArtifact) ([]byte, error) {
	if art.Schema == "" {
		art.Schema = ReviewSchemaVersion
	}
	if art.Comments == nil {
		art.Comments = []PRReviewComment{}
	}
	var b bytes.Buffer
	enc := json.NewEncoder(&b)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(art); err != nil {
		return nil, err
	}
	return b.Bytes(), nil
}

// ManviReviewArtifact is the bounded subset of raw `manvi review --json`
// (`serve.PRReviewResult`) translated into a `devcouncil.pr_review/v1`
// PRReviewArtifact before writing `pr-review.json`.
type ManviReviewArtifact struct {
	ReviewedHeadSHA    string            `json:"reviewed_head_sha,omitempty"`
	IncrementalFromSHA string            `json:"incremental_from_sha,omitempty"`
	FilesReviewed      []string          `json:"files_reviewed,omitempty"`
	Summary            string            `json:"summary,omitempty"`
	Comments           []PRReviewComment `json:"comments,omitempty"`

	// UnanchoredFindings are the IDs of the findings in ReviewRecord that could
	// not be placed on a changed line and so have no comment. Both are optional
	// and decoded leniently: they add a list, and must not cost the review.
	UnanchoredFindings json.RawMessage `json:"unanchored_findings,omitempty"`
	ReviewRecord       json.RawMessage `json:"review_record,omitempty"`

	// What the review left out. Only whether there is anything counts.
	FilesOmitted    json.RawMessage `json:"files_omitted,omitempty"`
	FilesSkipped    json.RawMessage `json:"files_skipped,omitempty"`
	FindingsOverCap json.RawMessage `json:"findings_over_cap,omitempty"`
	ReviewersAtCap  json.RawMessage `json:"reviewers_at_cap,omitempty"`
	Degraded        json.RawMessage `json:"degraded,omitempty"`
}

// leftOut reports whether a list or a count in the artifact has anything in it.
func leftOut(raw json.RawMessage) bool {
	switch strings.TrimSpace(string(raw)) {
	case "", "null", "[]", "0":
		return false
	}
	return true
}

// unplacedFindings returns the open findings that have no comment, worst first.
// What is missing or has another shape is left out.
func (art PRReviewArtifact) unplacedFindings() []dc.ReviewFinding {
	var ids []string
	var record struct {
		Findings []dc.ReviewFinding `json:"findings"`
	}
	_ = json.Unmarshal(art.UnanchoredFindings, &ids)
	_ = json.Unmarshal(art.ReviewRecord, &record)
	findings := slices.DeleteFunc(record.Findings, func(f dc.ReviewFinding) bool {
		return cmp.Or(f.Resolution, dc.ResolutionOpen) != dc.ResolutionOpen || !slices.Contains(ids, f.ID)
	})
	slices.SortStableFunc(findings, func(a, b dc.ReviewFinding) int {
		return cmp.Compare(severityRank(string(a.Severity)), severityRank(string(b.Severity)))
	})
	return findings
}

// incomplete reports whether the review may leave out a finding that is still
// open: files or findings were left out, no reviewer ran or one did not finish, or
// an unanchored finding cannot be read. An artifact with no review record does not
// show that a reviewer ran.
func (art PRReviewArtifact) incomplete() bool {
	var ids []string
	var record struct {
		Reviewers []dc.ReviewerRun   `json:"reviewers"`
		Findings  []dc.ReviewFinding `json:"findings"`
	}
	if slices.ContainsFunc([]json.RawMessage{art.FilesOmitted, art.FilesSkipped, art.FindingsOverCap, art.ReviewersAtCap, art.Degraded}, leftOut) {
		return true
	}
	if len(art.UnanchoredFindings) > 0 && json.Unmarshal(art.UnanchoredFindings, &ids) != nil {
		return true
	}
	if len(art.ReviewRecord) > 0 && json.Unmarshal(art.ReviewRecord, &record) != nil {
		return true
	}
	if slices.ContainsFunc(ids, func(id string) bool {
		return !slices.ContainsFunc(record.Findings, func(f dc.ReviewFinding) bool { return f.ID == id })
	}) {
		return true
	}
	return !ReviewersFinished(record.Reviewers)
}

// ManviTriagePersona is the entry Manvi puts in its list of reviewers for the
// triage model that can decide a change needs none. It is not a reviewer.
const ManviTriagePersona = "lappi-pr-triage"

// ReviewersFinished reports whether a reviewer ran and every one completed. The
// findings of one that failed or was cancelled are missing from the review.
func ReviewersFinished(runs []dc.ReviewerRun) bool {
	return slices.ContainsFunc(runs, func(run dc.ReviewerRun) bool { return run.Persona != ManviTriagePersona }) &&
		!slices.ContainsFunc(runs, func(run dc.ReviewerRun) bool { return run.Status != dc.ReviewerCompleted })
}

// FindingPath is the file in a finding's "path:line", or "" if it names none. The
// line is dropped: the finding is unplaced because that line is not to be trusted.
func FindingPath(location string) string {
	path := strings.TrimSpace(location)
	if at := strings.LastIndexByte(path, ':'); at >= 0 && strings.Trim(path[at+1:], "0123456789") == "" {
		path = path[:at]
	}
	if gitrev.CheckRepoPath(path) != nil {
		return ""
	}
	return path
}

// renderManviFinding is RenderInlineFinding for text straight from the artifact.
// Rendering sanitizes, so known patterns have to go first.
func renderManviFinding(f InlineFinding) (string, error) {
	body, err := UncoverReviewMarkdown(f.Body, redact.ScrubFallback)
	if err != nil {
		return "", fmt.Errorf("redact pr-review.json: %w", err)
	}
	f.Body = body
	return RenderInlineFinding(f), nil
}

// ParseManviReviewArtifact parses a `devcouncil.pr_review/v1` review artifact
// and constructs a PullRequestReviewRequest anchored to commitID. The model's
// text comes back rendered and sanitized. It must still go through
// ScrubPullRequestReviewRequest before posting. The artifact does not hold the
// reviewed source, so no suggested patch gets a commit button; see
// ParseManviReviewArtifactWithSource.
func ParseManviReviewArtifact(raw []byte, commitID string) (PullRequestReviewRequest, string, error) {
	req, headSHA, _, err := parseManviReviewArtifactWithScope(raw, commitID, nil)
	return req, headSHA, err
}

// ParseManviReviewArtifactWithSource is ParseManviReviewArtifact for a caller
// that has the reviewed files. sourceLine returns a line of the head commit
// without its "\n", or "" if it is not known.
func ParseManviReviewArtifactWithSource(raw []byte, commitID string, sourceLine func(path string, line int) string) (PullRequestReviewRequest, string, error) {
	req, headSHA, _, err := parseManviReviewArtifactWithScope(raw, commitID, sourceLine)
	return req, headSHA, err
}

// ParseManviReviewArtifactWithScope is ParseManviReviewArtifactWithSource and
// also returns the ThreadReconciliationScope derived from the review artifact.
func ParseManviReviewArtifactWithScope(raw []byte, commitID string, sourceLine func(path string, line int) string) (PullRequestReviewRequest, string, ThreadReconciliationScope, error) {
	return parseManviReviewArtifactWithScope(raw, commitID, sourceLine)
}

var (
	errInvalidReviewSchema  = errors.New("invalid pr-review.json schema")
	errInvalidReviewHeadSHA = errors.New("invalid pr-review.json head_sha")
	errInvalidReviewEvent   = errors.New("invalid pr-review.json event")
)

func parseManviReviewArtifactWithScope(raw []byte, commitID string, sourceLine func(path string, line int) string) (PullRequestReviewRequest, string, ThreadReconciliationScope, error) {
	if !isJSONObject(raw) {
		return PullRequestReviewRequest{}, "", ThreadReconciliationScope{}, errors.New("malformed pr-review.json")
	}
	var art PRReviewArtifact
	if err := json.Unmarshal(raw, &art); err != nil {
		return PullRequestReviewRequest{}, "", ThreadReconciliationScope{}, fmt.Errorf("malformed pr-review.json: %w", err)
	}
	if art.Schema != ReviewSchemaVersion {
		return PullRequestReviewRequest{}, "", ThreadReconciliationScope{}, fmt.Errorf("%w: %q", errInvalidReviewSchema, art.Schema)
	}
	headSHA := strings.TrimSpace(art.HeadSHA)
	if !gitrev.IsSHA40(headSHA) {
		return PullRequestReviewRequest{}, "", ThreadReconciliationScope{}, fmt.Errorf("%w: %q", errInvalidReviewHeadSHA, art.HeadSHA)
	}
	event := strings.TrimSpace(art.Event)
	if event == "" {
		event = "COMMENT"
	}
	switch event {
	case "COMMENT", "REQUEST_CHANGES":
	default:
		return PullRequestReviewRequest{}, "", ThreadReconciliationScope{}, fmt.Errorf("%w: %q", errInvalidReviewEvent, art.Event)
	}
	// Rendering sanitizes, so known patterns have to go first.
	summary, err := UncoverReviewMarkdown(art.Body, redact.ScrubFallback)
	if err != nil {
		return PullRequestReviewRequest{}, "", ThreadReconciliationScope{}, fmt.Errorf("redact pr-review.json: %w", err)
	}
	comments := make([]PullRequestReviewComment, 0, len(art.Comments))
	for _, c := range art.Comments {
		patch, dropped, err := cleanSuggestedPatch(c.SuggestedPatch, redact.ScrubFallback)
		if err != nil {
			return PullRequestReviewRequest{}, "", ThreadReconciliationScope{}, fmt.Errorf("redact pr-review.json: %w", err)
		}
		if dropped != "" {
			logDroppedPatch(c.Path, c.Line, dropped)
		}
		finding := InlineFinding{
			Path: c.Path, Line: c.Line, Side: c.Side,
			Severity: c.Severity, Persona: c.Persona, Category: c.Category,
			Confidence: c.Confidence, Quote: c.Quote, Body: c.Body,
			SuggestedPatch: patch,
		}
		if patch != "" && sourceLine != nil {
			finding.SourceLine = sourceLine(c.Path, c.Line)
		}
		body, err := renderManviFinding(finding)
		if err != nil {
			return PullRequestReviewRequest{}, "", ThreadReconciliationScope{}, err
		}
		comments = append(comments, PullRequestReviewComment{
			Path:              c.Path,
			Line:              c.Line,
			Side:              c.Side,
			Body:              body,
			Severity:          c.Severity,
			Fingerprint:       FindingFingerprint(c.Path, c.Category, c.Quote),
			SuggestedPatch:    patch,
			SuggestionApplies: suggestionApplies(finding),
		})
	}
	var unplaced []PullRequestReviewComment
	for _, f := range art.unplacedFindings() {
		body, err := renderManviFinding(InlineFinding{Severity: string(f.Severity), Body: f.Summary})
		if err != nil {
			return PullRequestReviewRequest{}, "", ThreadReconciliationScope{}, err
		}
		unplaced = append(unplaced, PullRequestReviewComment{Path: FindingPath(f.Location), Body: body, Severity: string(f.Severity)})
	}
	scope := ThreadReconciliationScope{
		FullPR:        strings.TrimSpace(art.IncrementalFromSHA) == "",
		ReviewedFiles: slices.Clone(art.FilesReviewed),
		Incomplete:    art.incomplete(),
	}
	return PullRequestReviewRequest{
		CommitID: commitID,
		Body:     SanitizeReviewMarkdown(summary),
		Event:    event,
		Comments: comments,
		Unplaced: unplaced,
	}, headSHA, scope, nil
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
// cfg.WorkflowRunHeadSHA before returning an error. If the only problem is that
// the pull request closed or has a newer head, that error is ErrPullRequestSuperseded.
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

	failClosed := func(desc string) error {
		statusErr := client.CreateCommitStatus(ctx, cfg.Owner, cfg.Repo, cfg.WorkflowRunHeadSHA, "error", desc)
		if statusErr != nil {
			return fmt.Errorf("%s (also failed to post error status: %w)", desc, statusErr)
		}
		return errors.New(desc)
	}

	// The commit still gets its `error` status, which also replaces any earlier
	// result. Only if that worked is this an ordinary end and not a failure.
	superseded := func(why string) error {
		const desc = "devcouncil pr-gate: superseded: pull request closed or updated; not a pass"
		if err := client.CreateCommitStatus(ctx, cfg.Owner, cfg.Repo, cfg.WorkflowRunHeadSHA, "error", desc); err != nil {
			return fmt.Errorf("%s (failed to post error status: %w)", desc, err)
		}
		return fmt.Errorf("%w: %s", ErrPullRequestSuperseded, why)
	}
	if cfg.Superseded {
		return superseded("the analysis found nothing left to review")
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

	// Defense in depth: never post success if the analysis job itself did not succeed.
	if rep.StatusState == "success" && cfg.AnalysisResult != "success" {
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
	if live.HeadRepoID != meta.HeadRepoID {
		return failClosed("devcouncil pr-gate: live PR head repo ID does not match metadata")
	}
	if !gitrev.IsSHA40(live.HeadSHA) {
		return failClosed("devcouncil pr-gate: artifact head_sha does not match live PR head SHA")
	}
	if live.HeadSHA != meta.HeadSHA {
		return superseded(fmt.Sprintf("PR #%d has a newer head commit", meta.PRNumber))
	}

	// Optional Manvi inline review artifact (pr-review.json). When present,
	// enforce symlink/size/JSON/SHA/scrubbing checks fail-closed before any
	// GitHub write API call.
	var (
		hasReview            bool
		hasReviewArtifact    bool
		scrubbedReq          PullRequestReviewRequest
		activeReviewComments []PullRequestReviewComment
		reconcileScope       ThreadReconciliationScope
	)
	reviewPath := filepath.Join(cfg.ArtifactsDir, "pr-review.json")
	if _, statErr := os.Lstat(reviewPath); statErr == nil {
		reviewBytes, err := ReadRegularFileBounded(reviewPath, MaxReviewArtifactBytes)
		if err != nil {
			if errors.Is(err, errArtifactOversized) {
				return failClosed("devcouncil pr-gate: review artifact exceeded size cap")
			}
			return failClosed("devcouncil pr-gate: invalid review artifact")
		}
		reviewReq, reviewedHeadSHA, scope, err := parseManviReviewArtifactWithScope(reviewBytes, meta.HeadSHA, nil)
		if err != nil {
			switch {
			case errors.Is(err, errInvalidReviewSchema):
				return failClosed("devcouncil pr-gate: invalid review schema")
			case errors.Is(err, errInvalidReviewHeadSHA):
				return failClosed("devcouncil pr-gate: invalid review head_sha")
			case errors.Is(err, errInvalidReviewEvent):
				return failClosed("devcouncil pr-gate: invalid review event")
			default:
				return failClosed("devcouncil pr-gate: malformed pr-review.json")
			}
		}
		if reviewedHeadSHA != meta.HeadSHA {
			return failClosed("devcouncil pr-gate: review artifact head_sha does not match metadata head_sha")
		}
		hasReviewArtifact = true
		activeReviewComments = slices.Concat(reviewReq.Comments, reviewReq.Unplaced)
		reconcileScope = scope
		// Optional, so a PostClient that cannot list comments only loses the
		// check for repeats.
		lister, _ := client.(ReviewCommentLister)
		scrubbedReq, hasReview, err = PreparePullRequestReview(ctx, lister, cfg.Owner, cfg.Repo, meta.PRNumber, reviewReq, cfg.Scrubber)
		if err != nil {
			return failClosed("devcouncil pr-gate: review egress scrubbing failed")
		}
	} else if !errors.Is(statErr, os.ErrNotExist) {
		return failClosed("devcouncil pr-gate: unable to inspect review artifact")
	}

	// Scrub the sticky PR comment markdown and commit status description
	// fail-closed before any GitHub write API call.
	scrubbedMD, err := ScrubMarkdown(ctx, mdText, cfg.Scrubber)
	if err != nil {
		return failClosed("devcouncil pr-gate: markdown egress scrubbing failed")
	}
	scrubbedStatusDesc, err := cfg.Scrubber.Scrub(ctx, rep.StatusDescription)
	if err != nil {
		return failClosed("devcouncil pr-gate: commit status egress scrubbing failed")
	}
	// GitHubClient redacts what it is given, which would start dcredact again for
	// the same text. That is skipped only if its scrubber is the one used above, and
	// its marker the one that ScrubMarkdown has checked line 1 for.
	upsertComment, createStatus := client.UpsertStickyComment, client.CreateCommitStatus
	if gh, ok := client.(*GitHubClient); ok && gh.Scrubber == cfg.Scrubber && gh.marker() == StickyMarker {
		upsertComment = gh.upsertStickyComment
		createStatus = func(ctx context.Context, owner, repo, sha, state, description string) error {
			return gh.postCommitStatus(ctx, owner, repo, sha, state, description, "")
		}
	}

	// Post or update the bot-authored sticky PR comment (both same-repo and fork PRs)
	// before posting the commit status so any failure can fail closed.
	if _, _, err := upsertComment(ctx, cfg.Owner, cfg.Repo, meta.PRNumber, scrubbedMD); err != nil {
		return failClosed("devcouncil pr-gate: upsert sticky comment failed")
	}

	// Post the scrubbed Manvi inline PR review before posting the commit status.
	if hasReview {
		if _, err := client.CreatePullRequestReview(ctx, cfg.Owner, cfg.Repo, meta.PRNumber, scrubbedReq); err != nil {
			return failClosed("devcouncil pr-gate: post pull request review failed")
		}
	}

	// Reconcile addressed bot review threads after deduplicated review posting
	// (including clean pushes with zero remaining findings) before posting the
	// final commit status.
	if hasReviewArtifact {
		threadLister, canList := client.(ReviewThreadLister)
		threadResolver, canResolve := client.(ReviewThreadResolver)
		if canList && canResolve {
			// The review is posted, so an open thread is no reason to fail.
			resolved, err := ResolveAddressedThreads(ctx, threadLister, threadResolver, cfg.Owner, cfg.Repo, meta.PRNumber, activeReviewComments, reconcileScope)
			if err != nil && cfg.Warn != nil {
				cfg.Warn(fmt.Sprintf("devcouncil pr-gate: some addressed review threads stay open (%d resolved): %v", resolved, err))
			}
		}
	}

	// Post commit status on the verified PR head SHA last so branch protection
	// only sees a success status after all artifacts and reviews publish cleanly.
	if err := createStatus(ctx, cfg.Owner, cfg.Repo, meta.HeadSHA, rep.StatusState, scrubbedStatusDesc); err != nil {
		return fmt.Errorf("devcouncil pr-gate: post commit status: %w", err)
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
