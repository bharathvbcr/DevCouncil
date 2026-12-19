// Package prslice orchestrates token-bounded PR context slicing in Go by
// combining `devmap blast` seed metadata, unified diff hunks, and bounded warm
// `devmap explore` calls without modifying the pinned Rust `devmap` binary.
//
// Security and separation invariants:
//   - Output is strictly separate from `prgate.Report`: base-tier PR Gate
//     comments, SARIF uploads, and commit statuses never expose source code.
//   - Index identity (`Status.DBPath`, `Status.GenerationID`) and `HeadSHA`
//     are verified across `blast` and every `explore` call; any drift fails
//     closed with a structured `*SliceError`.
//   - Secret paths are withheld via `policy.WithholdSecretDiff` and
//     `policy.SecretPathSpelling`, and `devmap explore` withheld flags are
//     preserved.
package prslice

import (
	"fmt"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

const (
	// SchemaVersion is the JSON schema identifier for PR context slices.
	SchemaVersion = "devcouncil.pr_slice/v1"

	// DefaultTokenBudget is the default LLM input token budget for a PR slice.
	DefaultTokenBudget = 4000

	// DefaultMaxExploreCalls bounds per-PR `devmap explore` queries by default.
	DefaultMaxExploreCalls = 12

	// HardMaxExploreCalls is the absolute upper bound on `devmap explore`
	// calls per PR to prevent timeouts on large sweeps.
	HardMaxExploreCalls = 50

	// DefaultExploreDepth is the default call-graph depth for `devmap explore`.
	DefaultExploreDepth = 2

	// DefaultMinExploreBudget is the minimum per-call budget passed to `explore`.
	DefaultMinExploreBudget = 400
)

// ErrorCode classifies fail-closed errors from PR slice assembly.
type ErrorCode string

const (
	ErrCodeInvalidInput     ErrorCode = "invalid_input"
	ErrCodeBinaryInsideRepo ErrorCode = "binary_inside_repo"
	ErrCodeHeadMismatch     ErrorCode = "head_mismatch"
	ErrCodeIndexUnavailable ErrorCode = "index_unavailable"
	ErrCodeIndexDrift       ErrorCode = "index_drift"
	ErrCodeBlastFailed      ErrorCode = "blast_failed"
	ErrCodeExploreFailed    ErrorCode = "explore_failed"
	ErrCodeDiffFailed       ErrorCode = "diff_failed"
)

// SliceError is a structured fail-closed error returned by the PR slicer.
type SliceError struct {
	Code                 ErrorCode `json:"code"`
	Message              string    `json:"message"`
	ExpectedDBPath       string    `json:"expected_db_path,omitempty"`
	ActualDBPath         string    `json:"actual_db_path,omitempty"`
	ExpectedGenerationID int       `json:"expected_generation_id,omitempty"`
	ActualGenerationID   int       `json:"actual_generation_id,omitempty"`
	ExpectedHeadSHA      string    `json:"expected_head_sha,omitempty"`
	ActualHeadSHA        string    `json:"actual_head_sha,omitempty"`
	Cause                error     `json:"-"`
}

func (e *SliceError) Error() string {
	if e == nil {
		return "<nil>"
	}
	if e.Cause != nil {
		return fmt.Sprintf("prslice[%s]: %s: %v", e.Code, e.Message, e.Cause)
	}
	return fmt.Sprintf("prslice[%s]: %s", e.Code, e.Message)
}

func (e *SliceError) Unwrap() error {
	if e == nil {
		return nil
	}
	return e.Cause
}

// Options configures PR context slice assembly.
type Options struct {
	// BaseSHA is the base revision or commit SHA passed to `devmap blast --since`
	// and git range diff extraction. Required.
	BaseSHA string

	// HeadSHA is the expected 40-hex HEAD commit SHA. When empty in
	// AssembleFromRepo, it is resolved from `git rev-parse HEAD`.
	HeadSHA string

	// TokenBudget is the hard upper bound on estimated tokens in the assembled
	// slice. Zero uses DefaultTokenBudget.
	TokenBudget int

	// MaxExploreCalls caps `devmap explore` queries per PR. Zero uses
	// DefaultMaxExploreCalls. Values above HardMaxExploreCalls are rejected.
	MaxExploreCalls int

	// ExploreDepth is the call-graph depth passed to `devmap explore` (1..64).
	// Zero uses DefaultExploreDepth.
	ExploreDepth int

	// ExploreBudget is the per-call token budget passed to `devmap explore`.
	// Zero derives a bounded per-call budget from TokenBudget.
	ExploreBudget int

	// MinConfidence is the minimum edge confidence passed to `devmap explore`
	// (0..1).
	MinConfidence float64

	// GrepSearcher is an optional bounded dcgrep client used to attach derived
	// lexical fallback annotations when CompletenessEnvelope.WalkIncomplete is
	// true. When nil in AssembleFromRepo, an installed dcgrep binary is
	// resolved automatically if available.
	GrepSearcher devmap.LexicalSearcher

	// LexicalFallback configures explicit timeout and hit limits for optional
	// dcgrep fallback annotations.
	LexicalFallback devmap.LexicalFallbackOptions
}

// IndexIdentity records the verified DevMap snapshot identity used across
// `blast` and every `explore` query in the slice.
type IndexIdentity struct {
	DBPath       string `json:"db_path"`
	GenerationID int    `json:"generation_id"`
	HeadSHA      string `json:"head_sha"`
}

// CountSummary tracks packing completeness and token usage for a slice section.
type CountSummary struct {
	Shown      int  `json:"shown"`
	Hidden     int  `json:"hidden"`
	Total      int  `json:"total"`
	Truncated  bool `json:"truncated"`
	TokensUsed int  `json:"tokens_used"`
}

// ExploreSummary records how many ranked seeds were queried via `devmap explore`
// versus omitted due to the per-PR call cap.
type ExploreSummary struct {
	Attempted    int `json:"attempted"`
	Cap          int `json:"cap"`
	TotalSeeds   int `json:"total_seeds"`
	OmittedSeeds int `json:"omitted_seeds"`
}

// RankedSeed is a deduplicated `devmap.BlastSeed` ranked by changed-line count.
type RankedSeed struct {
	FilePath      string `json:"file_path"`
	QualifiedName string `json:"qualified_name"`
	StartLine     int    `json:"start_line"`
	EndLine       int    `json:"end_line"`
	ChangedLines  int    `json:"changed_lines"`
}

// DiffHunk is one parsed unified diff hunk for a changed repository file.
type DiffHunk struct {
	FilePath  string `json:"file_path"`
	Header    string `json:"header"`
	OldStart  int    `json:"old_start"`
	OldCount  int    `json:"old_count"`
	NewStart  int    `json:"new_start"`
	NewCount  int    `json:"new_count"`
	Additions int    `json:"additions"`
	Deletions int    `json:"deletions"`
	Body      string `json:"body"`
	Tokens    int    `json:"tokens"`
	SeedRank  int    `json:"seed_rank,omitempty"`
}

// SymbolDefinition is one deduplicated symbol definition retrieved from
// `devmap explore`.
type SymbolDefinition struct {
	ID                 string `json:"id"`
	SymbolName         string `json:"symbol_name"`
	QualifiedName      string `json:"qualified_name"`
	FilePath           string `json:"file_path"`
	Kind               string `json:"kind"`
	StartLine          int    `json:"start_line"`
	EndLine            int    `json:"end_line"`
	Source             string `json:"source,omitempty"`
	SourceOmittedBytes int    `json:"source_omitted_bytes,omitempty"`
	Withheld           string `json:"withheld,omitempty"`
	Tokens             int    `json:"tokens"`
}

// CallerSnippet is one deduplicated inbound caller reference and optional
// source snippet retrieved from `devmap explore`.
type CallerSnippet struct {
	SourceFile   string  `json:"source_file"`
	SourceSymbol string  `json:"source_symbol"`
	TargetFile   string  `json:"target_file"`
	TargetSymbol string  `json:"target_symbol"`
	EdgeKind     string  `json:"edge_kind"`
	Confidence   float64 `json:"confidence"`
	Snippet      string  `json:"snippet,omitempty"`
	Tokens       int     `json:"tokens"`
}

// GraphCompleteness records whether the DevMap blast and explore graph queries
// backing this slice were complete or partial/degraded.
type GraphCompleteness struct {
	Complete                  bool     `json:"complete"`
	BlastComplete             bool     `json:"blast_complete"`
	BlastSignals              []string `json:"blast_signals,omitempty"`
	BlastUnattributedMismatch bool     `json:"blast_unattributed_mismatch,omitempty"`
	ExploreWalkIncomplete     bool     `json:"explore_walk_incomplete,omitempty"`
	ExploreTruncated          bool     `json:"explore_truncated,omitempty"`
	ExploreHidden             int      `json:"explore_hidden,omitempty"`
	ExploreStale              bool     `json:"explore_stale,omitempty"`
	ExploreDegraded           []string `json:"explore_degraded,omitempty"`
	Reasons                   []string `json:"reasons,omitempty"`
}

// Slice is the deterministic, token-bounded PR review context payload.
// It is intentionally separate from `prgate.Report`.
type Slice struct {
	Schema               string                            `json:"schema"`
	Index                IndexIdentity                     `json:"index"`
	TokenBudget          int                               `json:"token_budget"`
	TokensUsed           int                               `json:"tokens_used"`
	Shown                int                               `json:"shown"`
	Hidden               int                               `json:"hidden"`
	Total                int                               `json:"total"`
	Truncated            bool                              `json:"truncated"`
	DiffTruncated        bool                              `json:"diff_truncated,omitempty"`
	GraphCompleteness    GraphCompleteness                 `json:"graph_completeness"`
	Explore              ExploreSummary                    `json:"explore"`
	DiffHunks            []DiffHunk                        `json:"diff_hunks"`
	DiffSummary          CountSummary                      `json:"diff_summary"`
	Definitions          []SymbolDefinition                `json:"definitions"`
	DefinitionsSummary   CountSummary                      `json:"definitions_summary"`
	Callers              []CallerSnippet                   `json:"callers"`
	CallersSummary       CountSummary                      `json:"callers_summary"`
	WithheldPaths        []string                          `json:"withheld_paths,omitempty"`
	OmittedSeedNames     []string                          `json:"omitted_seed_names,omitempty"`
	CompletenessEnvelope devmap.DevMapCompletenessEnvelope `json:"completeness_envelope"`
	// LexicalFallback carries optional bounded dcgrep candidate reference hits
	// tagged at StrengthDerived when CompletenessEnvelope.WalkIncomplete is
	// true. It never clears WalkIncomplete or sets Complete=true.
	LexicalFallback []devmap.LexicalFallbackHit `json:"lexical_fallback,omitempty"`
}

// RenderPrompt renders the packed slice into a deterministic, human- and
// LLM-readable prompt payload for multi-persona PR review.
func (s *Slice) RenderPrompt() string {
	if s == nil {
		return ""
	}
	var b strings.Builder
	fmt.Fprintf(&b, "# PR Context Slice (head=%s, budget=%d, tokens_used=%d, truncated=%t)\n",
		s.Index.HeadSHA, s.TokenBudget, s.TokensUsed, s.Truncated)
	if !s.GraphCompleteness.Complete {
		reasons := s.GraphCompleteness.Reasons
		if len(reasons) == 0 {
			reasons = []string{"graph completeness unverified"}
		}
		fmt.Fprintf(&b, "Warning: DevMap graph context is incomplete (%s); caller graph and symbol definitions may be partial.\n",
			strings.Join(reasons, ", "))
	}
	if s.Explore.OmittedSeeds > 0 {
		fmt.Fprintf(&b, "Note: %d of %d changed symbols omitted from explore (cap=%d); raw diff hunks included where budget allows.\n",
			s.Explore.OmittedSeeds, s.Explore.TotalSeeds, s.Explore.Cap)
	}
	if len(s.WithheldPaths) > 0 {
		fmt.Fprintf(&b, "Withheld secret paths: %s\n", strings.Join(s.WithheldPaths, ", "))
	}
	if s.CompletenessEnvelope.SchemaVersion > 0 && !s.CompletenessEnvelope.Complete {
		fmt.Fprintf(&b, "Completeness: complete=false (walk_incomplete=%t, truncated=%t, stale=%t, reasons=%s)\n",
			s.CompletenessEnvelope.IsWalkIncomplete(),
			s.CompletenessEnvelope.Truncated,
			s.CompletenessEnvelope.Stale,
			strings.Join(s.CompletenessEnvelope.DegradedReasons, ", "))
	}

	if len(s.DiffHunks) > 0 {
		b.WriteString("\n## Diff Hunks\n")
		for _, h := range s.DiffHunks {
			fmt.Fprintf(&b, "### %s %s\n```diff\n%s\n```\n", h.FilePath, h.Header, h.Body)
		}
	}

	if len(s.Definitions) > 0 {
		b.WriteString("\n## Symbol Definitions\n")
		for _, d := range s.Definitions {
			fmt.Fprintf(&b, "### %s:%d-%d %s %s\n", d.FilePath, d.StartLine, d.EndLine, d.Kind, d.QualifiedName)
			if d.Withheld != "" {
				fmt.Fprintf(&b, "(source withheld: %s)\n", d.Withheld)
			} else if d.Source != "" {
				fmt.Fprintf(&b, "```\n%s\n```\n", d.Source)
			}
		}
	}

	if len(s.Callers) > 0 {
		b.WriteString("\n## Callers\n")
		for _, c := range s.Callers {
			fmt.Fprintf(&b, "- %s::%s -> %s::%s (%s, conf=%.2f)\n",
				c.SourceFile, c.SourceSymbol, c.TargetFile, c.TargetSymbol, c.EdgeKind, c.Confidence)
			if c.Snippet != "" {
				fmt.Fprintf(&b, "```\n%s\n```\n", c.Snippet)
			}
		}
	}

	if len(s.LexicalFallback) > 0 {
		b.WriteString("\n## Lexical Fallback References (derived, non-proven)\n")
		for _, hit := range s.LexicalFallback {
			fmt.Fprintf(&b, "- %s:%d (query=%s, strength=%s)\n",
				hit.FilePath, hit.LineNumber, hit.Query, hit.Strength)
		}
	}

	return b.String()
}
