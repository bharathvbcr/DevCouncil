// Package slice implements two-stage DevMap structural index compression
// (Stage 1) and per-persona call-graph slice routing (Stage 2) for internal
// host-plane pull request reviews.
//
// Privacy and security invariants:
//   - Stage 1 indexes and Stage 2 routed slices are strictly internal
//     host-plane payloads and MUST NEVER be serialized into public prgate.Report
//     comments, SARIF messages, or GitHub annotations.
//   - Every repository path is validated with gitrev.CheckRepoPath and checked
//     against policy.SecretPathSpelling before any file content or diff hunk
//     is read or routed.
//   - All output is deterministic (no timestamps, sorted collections) and
//     never shares state between reviewer personas.
package slice

import "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"

const (
	// DefaultMaxIndexTokens caps the rendered Stage 1 structural index so
	// even a 30+ file cross-cutting PR fits cleanly under 1,500 tokens.
	DefaultMaxIndexTokens = 1500

	// DefaultPersonaMaxInputTokens is the default per-persona token budget
	// for Stage 1 index + Stage 2 routed slices + safety reserve.
	DefaultPersonaMaxInputTokens = 3200

	// DefaultSafetyReserveTokens reserves mandatory budget for unattributed
	// diff hunks and sensitive paths so routing filters cannot hide them.
	DefaultSafetyReserveTokens = 600

	// DefaultMaxCallerHops bounds how far inbound callers are routed.
	DefaultMaxCallerHops = 2

	// Focus tag vocabulary for Stage 1 tagging and Stage 2 persona routing.
	TagAll              = "all"
	TagSecurityBoundary = "security_boundary"
	TagIOBoundary       = "io_boundary"
	TagStateMutation    = "state_mutation"
	TagConcurrency      = "concurrency"
	TagConfig           = "config"
	TagSensitive        = "sensitive"
	TagTest             = "test"
	TagUI               = "ui"

	// RoutedSlice kinds.
	SliceKindSeed         = "seed"
	SliceKindCaller       = "caller"
	SliceKindTest         = "test"
	SliceKindUnattributed = "unattributed"
	SliceKindSensitive    = "sensitive"
	SliceKindFallbackDiff = "fallback_diff"
)

// SymbolMetadata carries optional DevMap Advanced resolution details
// (signatures, boundary annotations, and inline context) for a symbol.
type SymbolMetadata struct {
	Signature  string
	Boundaries []string
	Snippet    string
}

// IndexInput holds the deterministic Stage 1 inputs: a DevMap Blast graph plus
// diff metadata and optional dcverify risk tags / Advanced symbol resolutions.
type IndexInput struct {
	BaseSHA        string
	HeadSHA        string
	Blast          *devmap.Blast
	ChangedFiles   []string
	SensitiveFiles []string
	RiskTags       map[string][]string
	SymbolMeta     map[string]SymbolMetadata
	MaxIndexTokens int
}

// IndexedFile summarizes one changed file in the Stage 1 structural index.
type IndexedFile struct {
	Path         string   `json:"path"`
	Status       string   `json:"status"`
	RenamedFrom  string   `json:"renamed_from,omitempty"`
	Sensitive    bool     `json:"sensitive,omitempty"`
	Unattributed bool     `json:"unattributed,omitempty"`
	Tags         []string `json:"tags,omitempty"`
	RiskTags     []string `json:"risk_tags,omitempty"`
}

// IndexedSymbol represents one changed seed symbol in the Stage 1 index.
type IndexedSymbol struct {
	FilePath      string   `json:"file_path"`
	QualifiedName string   `json:"qualified_name"`
	StartLine     int      `json:"start_line,omitempty"`
	EndLine       int      `json:"end_line,omitempty"`
	Signature     string   `json:"signature,omitempty"`
	Tags          []string `json:"tags,omitempty"`
	Snippet       string   `json:"snippet,omitempty"`
}

// IndexedCaller represents one inbound caller reached by DevMap blast.
type IndexedCaller struct {
	Distance      int      `json:"distance"`
	FilePath      string   `json:"file_path"`
	QualifiedName string   `json:"qualified_name"`
	Signature     string   `json:"signature,omitempty"`
	Tags          []string `json:"tags,omitempty"`
	Snippet       string   `json:"snippet,omitempty"`
}

// IndexedTest represents one affected test file reached by DevMap blast.
type IndexedTest struct {
	Distance int    `json:"distance"`
	Path     string `json:"path"`
}

// UnattributedEntry marks changed lines DevMap could not attribute to a symbol.
type UnattributedEntry struct {
	Path          string `json:"path"`
	Reason        string `json:"reason"`
	NearestSymbol string `json:"nearest_symbol,omitempty"`
}

// StructuralIndex is the Stage 1 compressed manifest shared across personas.
type StructuralIndex struct {
	BaseSHA        string              `json:"base_sha,omitempty"`
	HeadSHA        string              `json:"head_sha,omitempty"`
	BlastAvailable bool                `json:"blast_available"`
	Complete       bool                `json:"complete"`
	Files          []IndexedFile       `json:"files"`
	Seeds          []IndexedSymbol     `json:"seeds"`
	Impacted       []IndexedCaller     `json:"impacted"`
	Tests          []IndexedTest       `json:"tests"`
	Unattributed   []UnattributedEntry `json:"unattributed"`
	SensitiveFiles []string            `json:"sensitive_files,omitempty"`
	RedactedFiles  []string            `json:"redacted_files,omitempty"`
	Unavailable    []string            `json:"unavailable,omitempty"`
}

// SlicePolicy configures Stage 2 per-persona routing and token budgeting.
type SlicePolicy struct {
	MaxInputTokens      int      `json:"max_input_tokens,omitempty"`
	MaxCallerHops       int      `json:"max_caller_hops,omitempty"`
	PathGlobs           []string `json:"path_globs,omitempty"`
	FocusTags           []string `json:"focus_tags,omitempty"`
	IncludeTests        bool     `json:"include_tests,omitempty"`
	SafetyReserveTokens int      `json:"safety_reserve_tokens,omitempty"`
}

// RoutedSlice is one budgeted context slice routed to a single persona.
type RoutedSlice struct {
	Path            string   `json:"path"`
	Kind            string   `json:"kind"`
	Distance        int      `json:"distance,omitempty"`
	Tags            []string `json:"tags,omitempty"`
	Symbols         []string `json:"symbols,omitempty"`
	Callers         []string `json:"callers,omitempty"`
	AffectedTests   []string `json:"affected_tests,omitempty"`
	Snippet         string   `json:"snippet,omitempty"`
	EstimatedTokens int      `json:"estimated_tokens"`
}

// PersonaSliceBundle is the Stage 2 output for one isolated reviewer persona.
type PersonaSliceBundle struct {
	PersonaID            string        `json:"persona_id"`
	Persona              string        `json:"persona"`
	Policy               SlicePolicy   `json:"policy"`
	IndexText            string        `json:"index_text"`
	IndexTokens          int           `json:"index_tokens"`
	Slices               []RoutedSlice `json:"slices,omitempty"`
	SafetySlices         []RoutedSlice `json:"safety_slices,omitempty"`
	TotalTokens          int           `json:"total_tokens"`
	BudgetTokens         int           `json:"budget_tokens"`
	FallbackUsed         bool          `json:"fallback_used,omitempty"`
	UnattributedIncluded []string      `json:"unattributed_included,omitempty"`
	SensitiveIncluded    []string      `json:"sensitive_included,omitempty"`
}
