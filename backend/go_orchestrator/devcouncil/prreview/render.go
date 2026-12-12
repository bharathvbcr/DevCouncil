package prreview

import (
	"context"
	"crypto/ed25519"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/modelrouter"
)

const (
	// StickyStatusMarker identifies the DevCouncil async review status comment
	// so it can be updated in place rather than spamming the PR timeline.
	StickyStatusMarker = "<!-- devcouncil:pr-review-status -->"
	// MaxInlineComments bounds inline comments in a single GitHub PR Review.
	MaxInlineComments = 50
	// MaxReviewBodyBytes stays safely under GitHub's 65,535-byte comment cap.
	MaxReviewBodyBytes = 60_000
	// DefaultRubricPath identifies the review rubric recorded in dc.PRReviewRecord.
	DefaultRubricPath = "devcouncil/prreview/multi-persona-rubric-v1"
)

const defaultRubricBody = "DevCouncil multi-persona PR review rubric v1: security, correctness, and diff-anchored actionable suggestions."

// InlineComment is a single right-side Pull Request Review comment anchored
// to a validated line/range within the current diff.
type InlineComment struct {
	Path      string `json:"path"`
	Line      int    `json:"line"`
	StartLine int    `json:"start_line,omitempty"`
	Side      string `json:"side"`
	Body      string `json:"body"`
}

// RenderedReview is the GitHub Pull Request Review payload produced by prreview.
type RenderedReview struct {
	CommitID       string          `json:"commit_id"`
	Event          string          `json:"event"` // COMMENT | REQUEST_CHANGES
	Body           string          `json:"body"`
	InlineComments []InlineComment `json:"comments,omitempty"`
	UnmappedCount  int             `json:"unmapped_count"`
}

// RenderInput holds everything needed to map persona findings to a PR review.
type RenderInput struct {
	Repository string
	PullNumber int
	BaseSHA    string
	HeadSHA    string
	Diff       string
	Outcome    *modelrouter.ReviewOutcome
}

// RenderReview maps persona findings onto current diff hunks, rendering inline
// comments with GitHub ```suggestion blocks where applicable and rolling any
// out-of-hunk findings into the top-level summary body.
func RenderReview(in RenderInput) RenderedReview {
	diffMap := ParseUnifiedDiff(in.Diff)
	var inline []InlineComment
	var unmapped []modelrouter.PersonaFinding
	hasBlocker := false

	if in.Outcome != nil {
		for _, f := range in.Outcome.Findings {
			if f.Severity == dc.SeverityBlocker {
				hasBlocker = true
			}
			cleanPath := normalizeDiffPath(f.Path)
			validPath := cleanPath != "" && gitrev.CheckRepoPath(cleanPath) == nil
			endLine := f.EndLine
			if endLine <= 0 {
				endLine = f.Line
			}

			if validPath && len(inline) < MaxInlineComments && f.Line > 0 && endLine >= f.Line && diffMap.ContainsRange(cleanPath, f.Line, endLine) {
				ic := InlineComment{
					Path: cleanPath,
					Line: endLine,
					Side: "RIGHT",
					Body: formatInlineFinding(f),
				}
				if endLine > f.Line {
					ic.StartLine = f.Line
				}
				inline = append(inline, ic)
			} else {
				unmapped = append(unmapped, f)
			}
		}
	}

	event := "COMMENT"
	if hasBlocker {
		event = "REQUEST_CHANGES"
	}

	var b strings.Builder
	b.WriteString("### DevCouncil AI Review\n\n")
	if in.Outcome != nil {
		fmt.Fprintf(&b, "- **Lane:** `%s`\n", in.Outcome.Lane)
		if in.Outcome.BatchJobID != "" {
			fmt.Fprintf(&b, "- **Batch job:** `%s`\n", in.Outcome.BatchJobID)
		}
		if len(in.HeadSHA) >= 12 {
			fmt.Fprintf(&b, "- **Commit:** `%s`\n", in.HeadSHA[:12])
		}
		fmt.Fprintf(&b, "- **Personas completed:** %d / %d\n", countCompleted(in.Outcome.Reviewers), len(in.Outcome.Reviewers))
		if strings.TrimSpace(in.Outcome.Summary) != "" {
			b.WriteString("\n")
			b.WriteString(strings.TrimSpace(in.Outcome.Summary))
			b.WriteString("\n")
		}
	}

	if len(unmapped) > 0 {
		b.WriteString("\n#### Additional Findings\n\n")
		for _, f := range unmapped {
			loc := ""
			if f.Path != "" {
				if f.Line > 0 {
					loc = fmt.Sprintf(" (`%s:%d`)", normalizeDiffPath(f.Path), f.Line)
				} else {
					loc = fmt.Sprintf(" (`%s`)", normalizeDiffPath(f.Path))
				}
			}
			title := strings.TrimSpace(f.Title)
			if title == "" {
				title = strings.TrimSpace(f.Body)
			}
			fmt.Fprintf(&b, "- **[%s / %s]**%s: %s\n", f.Severity, f.Persona, loc, title)
			if f.Title != "" && strings.TrimSpace(f.Body) != "" && f.Body != f.Title {
				fmt.Fprintf(&b, "  %s\n", strings.TrimSpace(f.Body))
			}
		}
	}

	body := b.String()
	if len(body) > MaxReviewBodyBytes {
		body = body[:MaxReviewBodyBytes] + "\n\n_(truncated)_"
	}

	return RenderedReview{
		CommitID:       in.HeadSHA,
		Event:          event,
		Body:           body,
		InlineComments: inline,
		UnmappedCount:  len(unmapped),
	}
}

// RenderScrubbed renders the review and enforces fail-closed egress scrubbing
// via redact.Scrubber across the top-level body and every inline comment.
func RenderScrubbed(ctx context.Context, in RenderInput, s *redact.Scrubber) (RenderedReview, error) {
	rev := RenderReview(in)

	scrubbedBody, err := s.Scrub(ctx, rev.Body)
	if err != nil {
		return RenderedReview{}, fmt.Errorf("scrub pr review body: %w", err)
	}
	if len(scrubbedBody) > MaxReviewBodyBytes {
		scrubbedBody = scrubbedBody[:MaxReviewBodyBytes] + "\n\n_(truncated)_"
	}
	rev.Body = scrubbedBody

	for i := range rev.InlineComments {
		scrubbedComment, err := s.Scrub(ctx, rev.InlineComments[i].Body)
		if err != nil {
			return RenderedReview{}, fmt.Errorf("scrub inline comment %d: %w", i, err)
		}
		rev.InlineComments[i].Body = scrubbedComment
	}
	return rev, nil
}

// RenderStickyStatus renders and fail-closed scrubs the sticky PR status comment.
func RenderStickyStatus(ctx context.Context, state, headSHA, detail string, s *redact.Scrubber) (string, error) {
	short := headSHA
	if len(short) > 12 {
		short = short[:12]
	}
	var b strings.Builder
	b.WriteString(StickyStatusMarker)
	b.WriteString("\n### DevCouncil Async Review Status\n\n")
	fmt.Fprintf(&b, "- **State:** `%s`\n", state)
	if short != "" {
		fmt.Fprintf(&b, "- **Commit:** `%s`\n", short)
	}
	if strings.TrimSpace(detail) != "" {
		fmt.Fprintf(&b, "- **Details:** %s\n", strings.TrimSpace(detail))
	}
	scrubbed, err := s.Scrub(ctx, b.String())
	if err != nil {
		return "", fmt.Errorf("scrub sticky status comment: %w", err)
	}
	if !strings.HasPrefix(scrubbed, StickyStatusMarker+"\n") && scrubbed != StickyStatusMarker {
		return "", errors.New("scrub sticky status comment: marker lost after redaction")
	}
	return scrubbed, nil
}

// BuildSignedPRReviewRecord constructs, signs with Ed25519, and validates a
// dc.PRReviewRecord for durable persistence.
func BuildSignedPRReviewRecord(
	jobID string,
	repository string,
	pullNumber int,
	baseSHA string,
	headSHA string,
	outcome *modelrouter.ReviewOutcome,
	keyID string,
	privKey ed25519.PrivateKey,
) (dc.PRReviewRecord, error) {
	if outcome == nil {
		return dc.PRReviewRecord{}, errors.New("prreview: review outcome is nil")
	}
	rubricSum := sha256.Sum256([]byte(defaultRubricBody))
	rubricHex := hex.EncodeToString(rubricSum[:])

	findings := make([]dc.ReviewFinding, 0, len(outcome.Findings))
	for i, f := range outcome.Findings {
		id := strings.TrimSpace(f.ID)
		if id == "" {
			id = fmt.Sprintf("PR-%d", i+1)
		}
		summary := strings.TrimSpace(f.Title)
		if summary == "" {
			summary = strings.TrimSpace(f.Body)
		}
		if summary == "" {
			summary = fmt.Sprintf("Finding from %s", f.Persona)
		}
		loc := ""
		if clean := normalizeDiffPath(f.Path); clean != "" {
			if f.Line > 0 {
				loc = fmt.Sprintf("%s:%d", clean, f.Line)
			} else {
				loc = clean
			}
		}
		findings = append(findings, dc.ReviewFinding{
			ID:         id,
			Severity:   f.Severity,
			Summary:    truncateBytes(summary, 2000),
			Location:   truncateBytes(loc, 512),
			Resolution: dc.ResolutionOpen,
		})
	}

	harness := "devcouncil_bedrock_batch"
	if outcome.Lane == dc.PRReviewLaneFlex {
		harness = "devcouncil_bedrock_flex"
	}

	rec := dc.PRReviewRecord{
		Schema:     dc.PRReviewRecordSchema,
		Repository: repository,
		PullNumber: pullNumber,
		BaseSHA:    baseSHA,
		HeadSHA:    headSHA,
		JobID:      jobID,
		Lane:       outcome.Lane,
		BatchJobID: outcome.BatchJobID,
		Harness:    harness,
		Rubric: dc.ReviewRubric{
			Path:   DefaultRubricPath,
			SHA256: rubricHex,
		},
		Isolation: dc.ReviewIsolation{
			Probe:  dc.IsolationPassed,
			Detail: "Isolated XML diff prompt with comment stripping and DevMap blast context",
		},
		Reviewers: outcome.Reviewers,
		Findings:  findings,
	}

	if err := rec.Sign(keyID, privKey); err != nil {
		return dc.PRReviewRecord{}, fmt.Errorf("sign pr review record: %w", err)
	}
	if err := rec.Validate(); err != nil {
		return dc.PRReviewRecord{}, fmt.Errorf("validate pr review record: %w", err)
	}
	return rec, nil
}

func formatInlineFinding(f modelrouter.PersonaFinding) string {
	var b strings.Builder
	title := strings.TrimSpace(f.Title)
	if title != "" {
		fmt.Fprintf(&b, "**[%s / %s] %s**\n\n", f.Severity, f.Persona, title)
	} else {
		fmt.Fprintf(&b, "**[%s / %s]**\n\n", f.Severity, f.Persona)
	}
	if body := strings.TrimSpace(f.Body); body != "" {
		b.WriteString(body)
		b.WriteString("\n")
	}
	if sug := strings.TrimRight(f.Suggestion, "\n"); sug != "" {
		// Guard against triple-backtick breakout inside suggestion blocks.
		safeSug := strings.ReplaceAll(sug, "```", "` ` `")
		b.WriteString("\n```suggestion\n")
		b.WriteString(safeSug)
		b.WriteString("\n```\n")
	}
	return strings.TrimSpace(b.String())
}

func countCompleted(runs []dc.ReviewerRun) int {
	n := 0
	for _, r := range runs {
		if r.Status == dc.ReviewerCompleted {
			n++
		}
	}
	return n
}

func truncateBytes(s string, maxBytes int) string {
	if len(s) <= maxBytes {
		return s
	}
	return s[:maxBytes]
}
