package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
)

// DefaultType3JaccardThreshold is the default MinHash Jaccard similarity
// threshold above which two PR diffs are reported as Type-3 near-clones.
const DefaultType3JaccardThreshold = 0.60

// ShingleSketchLen is the number of u32 lanes in a MinHash AST shingle sketch.
const ShingleSketchLen = 32

// BodySignature mirrors `devmap_extract::model::BodySignature`.
type BodySignature struct {
	Exact      uint64   `json:"exact"`
	Structural uint64   `json:"structural"`
	Nodes      uint32   `json:"nodes"`
	Sketch     []uint32 `json:"sketch,omitempty"`
}

// DiffSymbolFingerprint mirrors `devmap_query::DiffSymbolFingerprint`.
type DiffSymbolFingerprint struct {
	Path                  string         `json:"path"`
	QualifiedName         string         `json:"qualified_name"`
	Kind                  string         `json:"kind"`
	ChangeKind            string         `json:"change_kind"`
	BeforeDeclarationHash *uint64        `json:"before_declaration_hash,omitempty"`
	AfterDeclarationHash  *uint64        `json:"after_declaration_hash,omitempty"`
	BeforeBody            *BodySignature `json:"before_body,omitempty"`
	AfterBody             *BodySignature `json:"after_body,omitempty"`
	AfterSourceSHA256     string         `json:"after_source_sha256,omitempty"`
}

// DiffFileFingerprint mirrors `devmap_query::DiffFileFingerprint`.
type DiffFileFingerprint struct {
	Path        string `json:"path"`
	Status      string `json:"status"`
	IsASTParsed bool   `json:"is_ast_parsed"`
	RawSHA256   string `json:"raw_sha256,omitempty"`
}

// SymbolSignatureEntry mirrors `devmap_query::SymbolSignatureEntry`.
type SymbolSignatureEntry struct {
	Path            string         `json:"path"`
	QualifiedName   string         `json:"qualified_name"`
	Kind            string         `json:"kind"`
	DeclarationHash *uint64        `json:"declaration_hash,omitempty"`
	Body            *BodySignature `json:"body,omitempty"`
	SourceSHA256    string         `json:"source_sha256,omitempty"`
}

// DiffFingerprint is the decoded JSON output of `devmap diff-fingerprint --json`.
type DiffFingerprint struct {
	SchemaVersion   uint32                  `json:"schema_version"`
	BaseSHA         string                  `json:"base_sha"`
	HeadSHA         string                  `json:"head_sha"`
	Type1Hash       string                  `json:"type1_hash"`
	Type2Hash       string                  `json:"type2_hash"`
	NonASTDigest    string                  `json:"non_ast_digest"`
	Sketch          []uint32                `json:"sketch,omitempty"`
	SignedBodyCount int                     `json:"signed_body_count"`
	Symbols         []DiffSymbolFingerprint `json:"symbols,omitempty"`
	ChangedFiles    []DiffFileFingerprint   `json:"changed_files,omitempty"`
	ExtraSymbols    []SymbolSignatureEntry  `json:"extra_symbols,omitempty"`
	Complete        bool                    `json:"complete"`
	DegradedReasons []string                `json:"degraded_reasons,omitempty"`
}

// DiffMatchKind classifies Stage 2 AST diff-fingerprint comparisons.
type DiffMatchKind string

const (
	DiffMatchNone            DiffMatchKind = ""
	DiffMatchType1Exact      DiffMatchKind = "type1_exact"
	DiffMatchType2Structural DiffMatchKind = "type2_structural"
	DiffMatchType3NearClone  DiffMatchKind = "type3_near_clone"
)

// DiffFingerprintComparison summarizes the semantic similarity of two PR diffs.
type DiffFingerprintComparison struct {
	MatchKind       DiffMatchKind
	Type1Match      bool
	Type2Match      bool
	NonASTIdentical bool
	SketchJaccard   float64
	HasSketch       bool
	// SafeAutoClose is true ONLY when Type-1 exact AST matches, non-AST digests
	// are identical, both fingerprints are complete, and at least one signed
	// body matched.
	SafeAutoClose bool
}

// SketchJaccard computes the estimated Jaccard similarity between two 32-lane
// MinHash AST shingle sketches.
func SketchJaccard(a, b []uint32) (float64, bool) {
	if len(a) != ShingleSketchLen || len(b) != ShingleSketchLen {
		return 0, false
	}
	matches := 0
	for i := 0; i < ShingleSketchLen; i++ {
		if a[i] == b[i] {
			matches++
		}
	}
	return float64(matches) / float64(ShingleSketchLen), true
}

// CompareDiffFingerprints compares two DiffFingerprints for Type-1 exact,
// Type-2 structural, and Type-3 MinHash near-clone equivalence.
func CompareDiffFingerprints(a, b *DiffFingerprint, minJaccard float64) DiffFingerprintComparison {
	if a == nil || b == nil {
		return DiffFingerprintComparison{}
	}
	if minJaccard <= 0 {
		minJaccard = DefaultType3JaccardThreshold
	}
	nonASTIdentical := a.NonASTDigest == b.NonASTDigest
	hasASTSignal := len(a.Symbols) > 0 && len(b.Symbols) > 0
	hasSigned := a.SignedBodyCount > 0 && b.SignedBodyCount > 0
	type1Match := hasASTSignal && a.Type1Hash != "" && a.Type1Hash == b.Type1Hash
	type2Match := hasSigned && a.Type2Hash != "" && a.Type2Hash == b.Type2Hash
	jaccard, hasSketch := SketchJaccard(a.Sketch, b.Sketch)

	if type1Match && nonASTIdentical {
		safeAutoClose := a.Complete && b.Complete && hasSigned
		score := jaccard
		if !hasSketch {
			score = 1.0
		}
		return DiffFingerprintComparison{
			MatchKind:       DiffMatchType1Exact,
			Type1Match:      true,
			Type2Match:      true,
			NonASTIdentical: true,
			SketchJaccard:   score,
			HasSketch:       true,
			SafeAutoClose:   safeAutoClose,
		}
	}

	if type2Match {
		score := jaccard
		if !hasSketch {
			score = 1.0
		}
		return DiffFingerprintComparison{
			MatchKind:       DiffMatchType2Structural,
			Type1Match:      type1Match,
			Type2Match:      true,
			NonASTIdentical: nonASTIdentical,
			SketchJaccard:   score,
			HasSketch:       true,
			SafeAutoClose:   false,
		}
	}

	if hasSketch && jaccard >= minJaccard {
		return DiffFingerprintComparison{
			MatchKind:       DiffMatchType3NearClone,
			Type1Match:      false,
			Type2Match:      false,
			NonASTIdentical: nonASTIdentical,
			SketchJaccard:   jaccard,
			HasSketch:       true,
			SafeAutoClose:   false,
		}
	}

	return DiffFingerprintComparison{
		MatchKind:       DiffMatchNone,
		Type1Match:      type1Match,
		Type2Match:      type2Match,
		NonASTIdentical: nonASTIdentical,
		SketchJaccard:   jaccard,
		HasSketch:       hasSketch,
		SafeAutoClose:   false,
	}
}

// DecodeDiffFingerprint decodes a `devmap diff-fingerprint --json` payload.
func DecodeDiffFingerprint(raw []byte) (*DiffFingerprint, error) {
	if len(raw) > maxBlastBytes {
		return nil, fmt.Errorf("devmap diff-fingerprint document exceeds %d bytes", maxBlastBytes)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap diff-fingerprint did not return a JSON object")
	}
	var fp DiffFingerprint
	if err := json.Unmarshal(trimmed, &fp); err != nil {
		return nil, fmt.Errorf("decode devmap diff-fingerprint: %w", err)
	}
	if fp.SchemaVersion == 0 {
		return nil, errors.New("devmap diff-fingerprint missing schema_version")
	}
	return &fp, nil
}

func validateDiffRev(label, rev string) error {
	if rev == "" || strings.HasPrefix(rev, "-") || strings.ContainsAny(rev, "\x00\r\n") {
		return fmt.Errorf("diff-fingerprint %s invalid: %q", label, rev)
	}
	return nil
}

// DiffFingerprint runs `devmap diff-fingerprint --base <base> --head <head> --json`.
func (c *Client) DiffFingerprint(ctx context.Context, baseRev, headRev string) (*DiffFingerprint, error) {
	if err := validateDiffRev("--base", baseRev); err != nil {
		return nil, err
	}
	if err := validateDiffRev("--head", headRev); err != nil {
		return nil, err
	}
	var raw json.RawMessage
	if _, err := c.decode(ctx, &raw, c.Timeout, "diff-fingerprint", "--base", baseRev, "--head", headRev); err != nil {
		return nil, err
	}
	return DecodeDiffFingerprint(raw)
}

// WorkingTreeDiffFingerprint runs `devmap diff-fingerprint --base <base> --working-tree [--extra-file <p>...] --json`.
func (c *Client) WorkingTreeDiffFingerprint(ctx context.Context, baseRev string, extraFiles []string) (*DiffFingerprint, error) {
	if err := validateDiffRev("--base", baseRev); err != nil {
		return nil, err
	}
	args := []string{"diff-fingerprint", "--base", baseRev, "--working-tree"}
	for _, p := range extraFiles {
		p = strings.TrimSpace(p)
		if p == "" || strings.HasPrefix(p, "-") || strings.ContainsAny(p, "\x00\r\n") {
			continue
		}
		args = append(args, "--extra-file", p)
	}
	var raw json.RawMessage
	if _, err := c.decode(ctx, &raw, c.Timeout, args...); err != nil {
		return nil, err
	}
	return DecodeDiffFingerprint(raw)
}
