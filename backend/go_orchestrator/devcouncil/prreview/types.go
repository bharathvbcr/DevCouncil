// Package prreview implements the embedded Go multi-persona pull request
// review engine, walkthrough/inline-suggestion rendering, and fail-closed
// egress scrubbing. It is a sibling to devcouncil/prgate so prgate remains
// strictly unchanged as the closed 10-message static verification gate.
package prreview

import (
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/modelrouter"
)

const (
	// StickyMarker identifies the DevCouncil PR Review sticky walkthrough
	// comment. Distinct from prgate.StickyMarker so they never overwrite each other.
	StickyMarker = "<!-- devcouncil:pr-review -->"

	// MaxCommentBytes stays strictly below GitHub's 65,536-byte comment cap.
	MaxCommentBytes = 60_000

	// MaxInlineSuggestions caps inline review comments per PR review.
	MaxInlineSuggestions = 30

	// DefaultMaxDiffBytes bounds diff size sent to LLM personas.
	DefaultMaxDiffBytes = 128 * 1024
)

// PersonaKind identifies one specialized reviewer persona.
type PersonaKind string

const (
	PersonaSecurity     PersonaKind = "security"
	PersonaArchitecture PersonaKind = "architecture"
	PersonaCorrectness  PersonaKind = "correctness"
	PersonaTests        PersonaKind = "tests"
)

// DefaultPersonas is the canonical set of parallel reviewer personas.
var DefaultPersonas = []PersonaKind{
	PersonaSecurity,
	PersonaArchitecture,
	PersonaCorrectness,
	PersonaTests,
}

// ReviewContext carries all inputs needed for an automated or interactive review.
type ReviewContext struct {
	Owner         string
	Repo          string
	PullNumber    int
	BaseSHA       string
	HeadSHA       string
	Title         string
	Body          string
	Private       bool
	Plan          string // public | free | pro | team | enterprise
	Trigger       modelrouter.TriggerKind
	CommandPrompt string
	FocusPath     string
	FocusLine     int
	RawDiff       string
	Blast         *devmap.Blast
}

// InlineSuggestion is one concrete code suggestion anchored to a valid diff line.
type InlineSuggestion struct {
	Path          string             `json:"path"`
	Line          int                `json:"line"`
	StartLine     int                `json:"start_line,omitempty"`
	Side          string             `json:"side,omitempty"`
	Persona       PersonaKind        `json:"persona"`
	Severity      dc.FindingSeverity `json:"severity"`
	Title         string             `json:"title"`
	Rationale     string             `json:"rationale"`
	SuggestedCode string             `json:"suggested_code,omitempty"`
}

// PersonaResult records the real execution outcome of a single reviewer persona.
type PersonaResult struct {
	ID          string                    `json:"id"`
	Persona     PersonaKind               `json:"persona"`
	Model       string                    `json:"model"`
	Tier        modelrouter.InferenceTier `json:"tier"`
	Status      dc.ReviewerStatus         `json:"status"`
	Summary     string                    `json:"summary"`
	Suggestions []InlineSuggestion        `json:"suggestions,omitempty"`
	BatchJobARN string                    `json:"batch_job_arn,omitempty"`
	Error       string                    `json:"error,omitempty"`
}

// ReviewOutcome is the complete output of a review orchestration pass.
type ReviewOutcome struct {
	Trigger         modelrouter.TriggerKind `json:"trigger"`
	Walkthrough     string                  `json:"walkthrough"`
	Reply           string                  `json:"reply,omitempty"`
	Suggestions     []InlineSuggestion      `json:"suggestions"`
	UnanchoredNotes []InlineSuggestion      `json:"unanchored_notes,omitempty"`
	PersonaRuns     []PersonaResult         `json:"persona_runs"`
	Record          *dc.PRReviewRecord      `json:"record,omitempty"`
	Degraded        bool                    `json:"degraded,omitempty"`
	DegradedReasons []string                `json:"degraded_reasons,omitempty"`
}
