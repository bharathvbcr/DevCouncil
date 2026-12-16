package prreview

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/llm"
	"github.com/bharathvbcr/DevCouncil/backend/llm/bedrock"
	"github.com/bharathvbcr/DevCouncil/backend/llm/budget"
)

// DefaultRubricPath is recorded in signed dc.ReviewRecord outputs when no
// custom rubric path is provided.
const DefaultRubricPath = ".devcouncil/pr-review-rubric.md"

// DefaultRubricBytes is the canonical PR review rubric used when callers do not
// supply custom rubric bytes.
var DefaultRubricBytes = []byte("# DevCouncil Multi-Persona PR Review Rubric\n1. Security & credential isolation\n2. Correctness, concurrency & error handling\n3. Call-graph blast-radius impact\n")

// Persona defines one independent reviewer persona in the multi-persona pool.
type Persona struct {
	ID           string
	Name         string
	Model        string
	SystemPrompt string
}

// DefaultPersonas returns two independent reviewer personas meeting
// dc.MinIndependentReviewers (2): a security auditor and a correctness reviewer.
func DefaultPersonas(model string) []Persona {
	if strings.TrimSpace(model) == "" {
		model = bedrock.DefaultModel
	}
	return []Persona{
		{
			ID:    "reviewer-security",
			Name:  "security_auditor",
			Model: model,
			SystemPrompt: "You are an independent security auditor reviewing a pull request diff. " +
				"Inspect only the provided diff and call-graph slice for security vulnerabilities, " +
				"auth/credential leaks, injection flaws, and unsafe trust boundaries. " +
				"Respond ONLY with JSON: {\"findings\":[{\"file\":\"path\",\"line\":1,\"severity\":\"blocker|major|nit\",\"summary\":\"...\",\"suggestion\":\"...\"}]}",
		},
		{
			ID:    "reviewer-correctness",
			Name:  "correctness_reviewer",
			Model: model,
			SystemPrompt: "You are an independent correctness reviewer inspecting a pull request diff. " +
				"Inspect only the provided diff and call-graph slice for logic bugs, nil/bounds errors, " +
				"race conditions, broken invariants, and missed caller updates. " +
				"Respond ONLY with JSON: {\"findings\":[{\"file\":\"path\",\"line\":1,\"severity\":\"blocker|major|nit\",\"summary\":\"...\",\"suggestion\":\"...\"}]}",
		},
	}
}

// Config configures the native Go multi-persona PR review runner.
type Config struct {
	// Provider optionally injects a custom llm.Provider (for tests). When nil,
	// Runner constructs a Bedrock Runtime adapter from Bedrock.
	Provider llm.Provider
	// Bedrock configures AWS Bedrock Runtime when Provider is nil.
	// ServiceTier defaults to bedrock.ServiceTierFlex ("flex").
	Bedrock bedrock.Config
	// Personas lists the independent reviewer personas to execute. Defaults to
	// DefaultPersonas; must contain at least dc.MinIndependentReviewers (2).
	Personas []Persona
	// BudgetLedgerPath is the path to the shared schema v3 budget ledger file
	// used when BudgetLedger is nil.
	BudgetLedgerPath string
	// BudgetLedger optionally supplies an already-opened shared budget ledger.
	BudgetLedger *budget.Ledger
	// BudgetCapNanoUSD is the hard spend cap in nano-USD (1 USD = 1e9 nano-USD).
	// Required > 0 when BudgetLedger is nil.
	BudgetCapNanoUSD int64
	// Scrubber optionally scrubs all LLM outputs via dcredact (fail-closed on error).
	Scrubber *redact.Scrubber
	// SigningKeyID and SigningKey sign the emitted dc.ReviewRecord.
	SigningKeyID string
	SigningKey   ed25519.PrivateKey
	// RubricPath and RubricBytes identify the rubric hashed into dc.ReviewRecord.
	RubricPath  string
	RubricBytes []byte
	// MaxTokens bounds per-persona output tokens (defaults to 2048).
	MaxTokens int
}

// ReviewRequest is one pull request review invocation.
type ReviewRequest struct {
	TaskID          string
	CriterionID     string
	CriterionText   string
	SubjectHash     string
	Diff            string
	IncrementalDiff string
	PreviousHeadSHA string
	Blast           *devmap.Blast
	SliceOptions    SliceOptions
}

// InlineComment is a scrubbed inline pull request review comment ready for GitHub.
type InlineComment struct {
	Path     string             `json:"path"`
	Line     int                `json:"line"`
	Side     string             `json:"side"`
	Body     string             `json:"body"`
	Severity dc.FindingSeverity `json:"severity"`
	Persona  string             `json:"persona"`
}

// ReviewResult is the output of a completed multi-persona PR review.
type ReviewResult struct {
	Record         *dc.ReviewRecord `json:"record"`
	InlineComments []InlineComment  `json:"inline_comments"`
	Sliced         SlicedContext    `json:"sliced"`
	SpentNanoUSD   int64            `json:"spent_nano_usd"`
	SettledCalls   int64            `json:"settled_calls"`
	LedgerSnapshot budget.Snapshot  `json:"ledger_snapshot"`
}

// Runner executes native Go multi-persona PR reviews against AWS Bedrock
// flex/batch tiers with mandatory schema v3 budget ledger settlement.
type Runner struct {
	cfg Config
}

// NewRunner validates cfg and constructs a native Go multi-persona review Runner.
func NewRunner(cfg Config) (*Runner, error) {
	if cfg.Provider == nil {
		tier := strings.ToLower(strings.TrimSpace(cfg.Bedrock.ServiceTier))
		if tier == "" {
			tier = bedrock.ServiceTierFlex
		}
		if tier != bedrock.ServiceTierFlex && tier != bedrock.ServiceTierBatch {
			return nil, fmt.Errorf("prreview: unsupported Bedrock service tier %q (must be %q or %q)", tier, bedrock.ServiceTierFlex, bedrock.ServiceTierBatch)
		}
		cfg.Bedrock.ServiceTier = tier
	}
	if len(cfg.Personas) == 0 {
		cfg.Personas = DefaultPersonas(bedrock.DefaultModel)
	}
	if len(cfg.Personas) < dc.MinIndependentReviewers {
		return nil, fmt.Errorf("prreview: at least %d independent personas are required (got %d)", dc.MinIndependentReviewers, len(cfg.Personas))
	}
	if cfg.BudgetLedger == nil {
		if strings.TrimSpace(cfg.BudgetLedgerPath) == "" {
			return nil, errors.New("prreview: BudgetLedger or BudgetLedgerPath is required (zero unbudgeted calls allowed)")
		}
		if cfg.BudgetCapNanoUSD <= 0 {
			return nil, errors.New("prreview: BudgetCapNanoUSD must be > 0 (hard spend cap required)")
		}
	}
	if strings.TrimSpace(cfg.RubricPath) == "" {
		cfg.RubricPath = DefaultRubricPath
	}
	if len(cfg.RubricBytes) == 0 {
		cfg.RubricBytes = DefaultRubricBytes
	}
	if cfg.MaxTokens <= 0 {
		cfg.MaxTokens = 2048
	}
	return &Runner{cfg: cfg}, nil
}

// GenerateEphemeralSigningKey creates a fresh ed25519 keypair for signing
// dc.ReviewRecord outputs when no persistent key is configured.
func GenerateEphemeralSigningKey() (ed25519.PublicKey, ed25519.PrivateKey, error) {
	return ed25519.GenerateKey(rand.Reader)
}

type rawPersonaResponse struct {
	Findings []rawPersonaFinding `json:"findings"`
}

type rawPersonaFinding struct {
	File       string `json:"file"`
	Line       int    `json:"line"`
	Severity   string `json:"severity"`
	Summary    string `json:"summary"`
	Suggestion string `json:"suggestion,omitempty"`
}

// Run slices the PR diff with DevMap blast-radius context, executes each
// independent reviewer persona through the shared budget-metered provider,
// scrubs outputs with dcredact, signs a dc.ReviewRecord, and returns inline comments.
func (r *Runner) Run(ctx context.Context, req ReviewRequest) (*ReviewResult, error) {
	if strings.TrimSpace(req.TaskID) == "" {
		return nil, errors.New("prreview: task_id is required")
	}
	if strings.TrimSpace(req.CriterionID) == "" {
		req.CriterionID = "pr-review-multi-persona"
	}
	if strings.TrimSpace(req.SubjectHash) == "" || !dc.ValidSubjectHash(req.SubjectHash) {
		return nil, fmt.Errorf("prreview: invalid subject_hash %q", req.SubjectHash)
	}

	privKey := r.cfg.SigningKey
	keyID := strings.TrimSpace(r.cfg.SigningKeyID)
	if len(privKey) == 0 {
		var err error
		_, privKey, err = GenerateEphemeralSigningKey()
		if err != nil {
			return nil, fmt.Errorf("prreview: generate signing key: %w", err)
		}
	}
	if keyID == "" {
		keyID = "devcouncil-prreview-ephemeral"
	}

	ledger := r.cfg.BudgetLedger
	if ledger == nil {
		var err error
		ledger, err = budget.Open(ctx, r.cfg.BudgetLedgerPath, r.cfg.BudgetCapNanoUSD)
		if err != nil {
			return nil, fmt.Errorf("prreview: open budget ledger: %w", err)
		}
	}

	baseProvider := r.cfg.Provider
	if baseProvider == nil {
		baseProvider = bedrock.New(r.cfg.Bedrock, nil)
	}
	metered := &budget.Provider{
		Inner:  baseProvider,
		Ledger: ledger,
		TaskID: req.TaskID,
	}

	sliceOpts := req.SliceOptions
	if sliceOpts.PreviousHeadSHA == "" {
		sliceOpts.PreviousHeadSHA = req.PreviousHeadSHA
	}
	if sliceOpts.IncrementalDiff == "" {
		sliceOpts.IncrementalDiff = req.IncrementalDiff
	}
	sliced := SliceContext(req.Diff, req.Blast, sliceOpts)

	// Build isolated XML/CDATA prompt for each persona (zero shared conversation history).
	isolatedUserPrompt := fmt.Sprintf(
		"<pr_review_slice>\n<![CDATA[\n%s\n]]>\n</pr_review_slice>\nReview the changed hunks and impacted symbols above and return JSON findings.",
		strings.ReplaceAll(sliced.PromptText, "]]>", "]] >"),
	)
	// Scrub the fully assembled prompt before it leaves the process; fail
	// closed (no provider call) when scrubbing fails.
	isolatedUserPrompt, err := scrubText(ctx, r.cfg.Scrubber, isolatedUserPrompt)
	if err != nil {
		return nil, fmt.Errorf("prreview: redact review prompt: %w", err)
	}

	var (
		reviewerRuns   []dc.ReviewerRun
		findings       []dc.ReviewFinding
		inlineComments []InlineComment
		seenFinding    = make(map[string]struct{})
		completedCount int
	)

	for _, persona := range r.cfg.Personas {
		model := strings.TrimSpace(persona.Model)
		if model == "" {
			model = bedrock.DefaultModel
		}
		llmReq := llm.Request{
			Model:     model,
			System:    persona.SystemPrompt,
			MaxTokens: r.cfg.MaxTokens,
			Messages: []llm.Message{
				{
					Role:    llm.RoleUser,
					Content: llm.Content{llm.TextBlock{Text: isolatedUserPrompt}},
				},
			},
		}

		rawText, callErr := invokeProviderText(ctx, metered, llmReq)
		if callErr != nil {
			reviewerRuns = append(reviewerRuns, dc.ReviewerRun{
				ID:      persona.ID,
				Persona: persona.Name,
				Model:   model,
				Status:  dc.ReviewerFailed,
				Error:   truncateReviewText(callErr.Error(), 512),
			})
			if errors.Is(callErr, budget.ErrExhausted) {
				return nil, fmt.Errorf("prreview: persona %s: %w", persona.Name, callErr)
			}
			continue
		}

		parsed, parseErr := parsePersonaFindings(rawText)
		if parseErr != nil {
			reviewerRuns = append(reviewerRuns, dc.ReviewerRun{
				ID:      persona.ID,
				Persona: persona.Name,
				Model:   model,
				Status:  dc.ReviewerFailed,
				Error:   truncateReviewText(parseErr.Error(), 512),
			})
			continue
		}

		completedCount++
		reviewerRuns = append(reviewerRuns, dc.ReviewerRun{
			ID:      persona.ID,
			Persona: persona.Name,
			Model:   model,
			Status:  dc.ReviewerCompleted,
		})

		for _, f := range parsed.Findings {
			summary := strings.TrimSpace(f.Summary)
			if summary == "" {
				continue
			}
			sev := normalizeSeverity(f.Severity)
			file := strings.TrimSpace(f.File)
			line := f.Line
			if line < 0 {
				line = 0
			}
			dedupKey := fmt.Sprintf("%s:%d:%s", file, line, strings.ToLower(summary))
			if _, exists := seenFinding[dedupKey]; exists {
				continue
			}
			seenFinding[dedupKey] = struct{}{}

			body := fmt.Sprintf("[%s / %s] %s", persona.Name, sev, summary)
			if sug := strings.TrimSpace(f.Suggestion); sug != "" {
				body += "\n\nSuggested fix: " + sug
			}

			// Scrub ALL LLM outputs through dcredact (fail closed if scrubbing fails).
			scrubbedSummary, err := scrubText(ctx, r.cfg.Scrubber, summary)
			if err != nil {
				return nil, fmt.Errorf("prreview: redact finding summary: %w", err)
			}
			scrubbedBody, err := scrubText(ctx, r.cfg.Scrubber, body)
			if err != nil {
				return nil, fmt.Errorf("prreview: redact inline comment: %w", err)
			}

			loc := file
			if file != "" && line > 0 {
				loc = fmt.Sprintf("%s:%d", file, line)
			}

			findings = append(findings, dc.ReviewFinding{
				ID:         fmt.Sprintf("PR-%d", len(findings)+1),
				Severity:   sev,
				Summary:    truncateReviewText(scrubbedSummary, 2048),
				Location:   truncateReviewText(loc, 512),
				Resolution: dc.ResolutionOpen,
			})

			if file != "" && line > 0 {
				inlineComments = append(inlineComments, InlineComment{
					Path:     file,
					Line:     line,
					Side:     "RIGHT",
					Body:     scrubbedBody,
					Severity: sev,
					Persona:  persona.Name,
				})
			}
		}
	}

	if completedCount < dc.MinIndependentReviewers {
		return nil, fmt.Errorf("prreview: only %d/%d independent reviewers completed", completedCount, dc.MinIndependentReviewers)
	}

	sort.Slice(inlineComments, func(i, j int) bool {
		if inlineComments[i].Path != inlineComments[j].Path {
			return inlineComments[i].Path < inlineComments[j].Path
		}
		if inlineComments[i].Line != inlineComments[j].Line {
			return inlineComments[i].Line < inlineComments[j].Line
		}
		return inlineComments[i].Persona < inlineComments[j].Persona
	})

	criterion := dc.AcceptanceCriterion{
		ID:          req.CriterionID,
		Description: req.CriterionText,
		Method:      dc.VerifyLLMReview,
		Required:    true,
	}
	if criterion.Description == "" {
		criterion.Description = "Multi-persona pull request review"
	}
	rubricSum := sha256.Sum256(r.cfg.RubricBytes)
	record := dc.ReviewRecord{
		Schema:                dc.ReviewRecordSchema,
		TaskID:                req.TaskID,
		AcceptanceCriterionID: req.CriterionID,
		SubjectHash:           req.SubjectHash,
		CriterionSHA256:       dc.CriterionDigest(criterion),
		Harness:               "devcouncil_prreview_bedrock",
		Rubric: dc.ReviewRubric{
			Path:   r.cfg.RubricPath,
			SHA256: hex.EncodeToString(rubricSum[:]),
		},
		Isolation: dc.ReviewIsolation{
			Probe:  dc.IsolationPassed,
			Detail: "Isolated per-persona fresh context with DevMap call-graph slice and CDATA diff wrapping",
		},
		Reviewers: reviewerRuns,
		Findings:  findings,
		Verdict:   reviewVerdict(findings),
	}
	if sliced.OmittedHunks > 0 {
		// Flag, in the signed record, that the reviewers did not see every
		// changed line.
		record.Isolation.Detail += fmt.Sprintf("; prompt size cap omitted or cut %d of %d changed hunks", sliced.OmittedHunks, len(sliced.ChangedHunks))
	}
	if err := record.Sign(keyID, privKey); err != nil {
		return nil, fmt.Errorf("prreview: sign review record: %w", err)
	}
	if err := record.Validate(); err != nil {
		return nil, fmt.Errorf("prreview: validate review record: %w", err)
	}

	snap, snapErr := ledger.Snapshot(ctx)
	if snapErr != nil {
		return nil, fmt.Errorf("prreview: snapshot budget ledger: %w", snapErr)
	}

	return &ReviewResult{
		Record:         &record,
		InlineComments: inlineComments,
		Sliced:         sliced,
		SpentNanoUSD:   snap.SpentNanoUSD,
		SettledCalls:   snap.Settled,
		LedgerSnapshot: snap,
	}, nil
}

func invokeProviderText(ctx context.Context, p llm.Provider, req llm.Request) (string, error) {
	stream, err := p.Stream(ctx, req)
	if err != nil {
		return "", err
	}
	defer stream.Close()

	var text strings.Builder
	for {
		chunk, err := stream.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return "", err
		}
		if chunk.Kind == llm.ChunkText {
			text.WriteString(chunk.Text)
		}
	}
	resp, err := stream.Response()
	if err != nil {
		return "", err
	}
	if text.Len() == 0 {
		for _, blk := range resp.Message.Content {
			if tb, ok := blk.(llm.TextBlock); ok {
				text.WriteString(tb.Text)
			}
		}
	}
	return strings.TrimSpace(text.String()), nil
}

func parsePersonaFindings(raw string) (*rawPersonaResponse, error) {
	s := strings.TrimSpace(raw)
	if idx := strings.Index(s, "{"); idx >= 0 {
		if end := strings.LastIndex(s, "}"); end > idx {
			s = s[idx : end+1]
		}
	}
	// A missing or null findings key is not a completed review: only an
	// explicit array (possibly empty) counts.
	var decoded struct {
		Findings *[]rawPersonaFinding `json:"findings"`
	}
	if err := json.Unmarshal([]byte(s), &decoded); err != nil {
		return nil, fmt.Errorf("parse persona JSON findings: %w", err)
	}
	if decoded.Findings == nil {
		return nil, errors.New("parse persona JSON findings: missing or null findings array")
	}
	return &rawPersonaResponse{Findings: *decoded.Findings}, nil
}

func normalizeSeverity(raw string) dc.FindingSeverity {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "blocker", "critical", "high":
		return dc.SeverityBlocker
	case "major", "medium", "warning":
		return dc.SeverityMajor
	default:
		return dc.SeverityNit
	}
}

func scrubText(ctx context.Context, scrubber *redact.Scrubber, raw string) (string, error) {
	if scrubber == nil {
		return raw, nil
	}
	return scrubber.Scrub(ctx, raw)
}

func truncateReviewText(s string, maxLen int) string {
	s = strings.TrimSpace(s)
	if len(s) <= maxLen {
		return s
	}
	return s[:maxLen]
}

// reviewVerdict is the record's explicit outcome: failed while any blocker
// finding is open, passed otherwise. Open major findings still reach verify
// through the findings list, which reports them on their own.
func reviewVerdict(findings []dc.ReviewFinding) dc.ReviewVerdict {
	for _, f := range findings {
		if f.Severity == dc.SeverityBlocker && f.Resolution == dc.ResolutionOpen {
			return dc.VerdictFailed
		}
	}
	return dc.VerdictPassed
}
