package devmap

import (
	"encoding/json"
	"fmt"
	"sort"
	"strings"
)

// HostContractVersion is the devmap host contract version required by this
// build. Version 2 requires the unified CompletenessEnvelope on graph responses
// and blast reports.
const HostContractVersion = 2

const (
	ResolutionAvailable   = "available"
	ResolutionUnavailable = "unavailable"
)

// CompletenessEnvelope is the unified completeness contract defined by
// backend/contracts/completeness.schema.json.
type CompletenessEnvelope struct {
	Staleness           CompletenessStaleness      `json:"staleness"`
	CapTruncation       CapTruncation              `json:"cap_truncation"`
	GraphCoverageGaps   []string                   `json:"graph_coverage_gaps"`
	CallBlindFiles      []CallBlindFile            `json:"call_blind_files"`
	UnmatchedTargets    []string                   `json:"unmatched_targets"`
	UnresolvedNamesakes UnresolvedNamesakesSummary `json:"unresolved_namesakes"`
	Resolution          ResolutionState            `json:"resolution"`
}

// CompletenessStaleness describes index freshness and queue state.
type CompletenessStaleness struct {
	Fresh            *bool   `json:"fresh"`
	GenerationID     *int    `json:"generation_id,omitempty"`
	Reason           string  `json:"reason,omitempty"`
	VerifiedAgeMS    *uint64 `json:"verified_age_ms,omitempty"`
	PendingCount     *uint64 `json:"pending_count,omitempty"`
	QuarantinedCount *uint64 `json:"quarantined_count,omitempty"`
}

// CapTruncation describes benign budget, depth, or node caps.
type CapTruncation struct {
	Truncated       bool   `json:"truncated"`
	BudgetTruncated *bool  `json:"budget_truncated,omitempty"`
	DepthCapped     *bool  `json:"depth_capped,omitempty"`
	NodeCapped      *bool  `json:"node_capped,omitempty"`
	Hidden          *int   `json:"hidden,omitempty"`
	NodesOmitted    *int   `json:"nodes_omitted,omitempty"`
	Reason          string `json:"reason,omitempty"`
}

// CallBlindFile identifies a touched file whose language/parser has no call extractor.
type CallBlindFile struct {
	Path     string `json:"path"`
	Language string `json:"language"`
}

// UnresolvedNamesakesSummary summarizes unresolved call sites sharing the target's bare name.
type UnresolvedNamesakesSummary struct {
	Present         bool  `json:"present"`
	Count           int   `json:"count"`
	Truncated       *bool `json:"truncated,omitempty"`
	NamesNotChecked *int  `json:"names_not_checked,omitempty"`
	SitesOmitted    *int  `json:"sites_omitted,omitempty"`
}

// ResolutionState describes whether symbol/edge resolution was available.
type ResolutionState struct {
	Status string `json:"status"`
	Reason string `json:"reason,omitempty"`
}

// CleanCompleteness returns an initialized CompletenessEnvelope with available
// resolution and no gaps.
func CleanCompleteness() CompletenessEnvelope {
	return CompletenessEnvelope{
		GraphCoverageGaps: []string{},
		CallBlindFiles:    []CallBlindFile{},
		UnmatchedTargets:  []string{},
		Resolution:        ResolutionState{Status: ResolutionAvailable},
	}
}

// Normalize ensures slices are non-nil and resolution status has a valid default.
func (c *CompletenessEnvelope) Normalize() {
	if c.GraphCoverageGaps == nil {
		c.GraphCoverageGaps = []string{}
	}
	if c.CallBlindFiles == nil {
		c.CallBlindFiles = []CallBlindFile{}
	}
	if c.UnmatchedTargets == nil {
		c.UnmatchedTargets = []string{}
	}
	if c.Resolution.Status == "" {
		c.Resolution.Status = ResolutionAvailable
	}
}

// IsStale reports whether the index is known stale or has pending/quarantined work.
func (c CompletenessEnvelope) IsStale() bool {
	if c.Staleness.Fresh != nil && !*c.Staleness.Fresh {
		return true
	}
	if c.Staleness.PendingCount != nil && *c.Staleness.PendingCount > 0 {
		return true
	}
	if c.Staleness.QuarantinedCount != nil && *c.Staleness.QuarantinedCount > 0 {
		return true
	}
	return false
}

// HasGraphGaps reports whether graph coverage gaps, call-blind files, unmatched
// targets, or unavailable resolution affect this answer.
func (c CompletenessEnvelope) HasGraphGaps() bool {
	return len(c.GraphCoverageGaps) > 0 ||
		len(c.CallBlindFiles) > 0 ||
		len(c.UnmatchedTargets) > 0 ||
		c.Resolution.Status == ResolutionUnavailable
}

// IsIncomplete reports whether any completeness signal is present.
func (c CompletenessEnvelope) IsIncomplete() bool {
	return c.CapTruncation.Truncated ||
		c.HasGraphGaps() ||
		c.IsStale() ||
		c.UnresolvedNamesakes.Present
}

// PushCoverageGap records a deduplicated graph coverage gap.
func (c *CompletenessEnvelope) PushCoverageGap(gap string) {
	gap = strings.TrimSpace(gap)
	if gap == "" {
		return
	}
	for _, existing := range c.GraphCoverageGaps {
		if existing == gap {
			return
		}
	}
	c.GraphCoverageGaps = append(c.GraphCoverageGaps, gap)
}

// PushCallBlindFile records a deduplicated call-blind file.
func (c *CompletenessEnvelope) PushCallBlindFile(file CallBlindFile) {
	if file.Path == "" {
		return
	}
	for _, existing := range c.CallBlindFiles {
		if existing.Path == file.Path && existing.Language == file.Language {
			return
		}
	}
	c.CallBlindFiles = append(c.CallBlindFiles, file)
}

// PushUnmatchedTarget records a deduplicated unmatched target.
func (c *CompletenessEnvelope) PushUnmatchedTarget(target string) {
	target = strings.TrimSpace(target)
	if target == "" {
		return
	}
	for _, existing := range c.UnmatchedTargets {
		if existing == target {
			return
		}
	}
	c.UnmatchedTargets = append(c.UnmatchedTargets, target)
}

// Merge folds another CompletenessEnvelope into c, preserving the worst signal.
func (c *CompletenessEnvelope) Merge(other CompletenessEnvelope) {
	c.Normalize()
	other.Normalize()

	// Staleness: false outranks nil outranks true.
	switch {
	case (c.Staleness.Fresh != nil && !*c.Staleness.Fresh) || (other.Staleness.Fresh != nil && !*other.Staleness.Fresh):
		f := false
		c.Staleness.Fresh = &f
	case c.Staleness.Fresh == nil || other.Staleness.Fresh == nil:
		c.Staleness.Fresh = nil
	default:
		t := true
		c.Staleness.Fresh = &t
	}
	if c.Staleness.GenerationID == nil && other.Staleness.GenerationID != nil {
		g := *other.Staleness.GenerationID
		c.Staleness.GenerationID = &g
	}
	if other.Staleness.Reason != "" && (c.Staleness.Reason == "" || (other.Staleness.Fresh != nil && !*other.Staleness.Fresh)) {
		c.Staleness.Reason = other.Staleness.Reason
	}
	if other.Staleness.PendingCount != nil {
		v := *other.Staleness.PendingCount
		if c.Staleness.PendingCount == nil || v > *c.Staleness.PendingCount {
			c.Staleness.PendingCount = &v
		}
	}
	if other.Staleness.QuarantinedCount != nil {
		v := *other.Staleness.QuarantinedCount
		if c.Staleness.QuarantinedCount == nil || v > *c.Staleness.QuarantinedCount {
			c.Staleness.QuarantinedCount = &v
		}
	}

	// Cap truncation.
	if other.CapTruncation.Truncated {
		c.CapTruncation.Truncated = true
	}
	if other.CapTruncation.BudgetTruncated != nil && *other.CapTruncation.BudgetTruncated {
		t := true
		c.CapTruncation.BudgetTruncated = &t
	}
	if other.CapTruncation.DepthCapped != nil && *other.CapTruncation.DepthCapped {
		t := true
		c.CapTruncation.DepthCapped = &t
	}
	if other.CapTruncation.NodeCapped != nil && *other.CapTruncation.NodeCapped {
		t := true
		c.CapTruncation.NodeCapped = &t
	}
	if other.CapTruncation.Hidden != nil && *other.CapTruncation.Hidden > 0 {
		h := *other.CapTruncation.Hidden
		if c.CapTruncation.Hidden != nil {
			h += *c.CapTruncation.Hidden
		}
		c.CapTruncation.Hidden = &h
	}
	if other.CapTruncation.NodesOmitted != nil && *other.CapTruncation.NodesOmitted > 0 {
		n := *other.CapTruncation.NodesOmitted
		if c.CapTruncation.NodesOmitted != nil {
			n += *c.CapTruncation.NodesOmitted
		}
		c.CapTruncation.NodesOmitted = &n
	}
	if other.CapTruncation.Reason != "" {
		if c.CapTruncation.Reason == "" {
			c.CapTruncation.Reason = other.CapTruncation.Reason
		} else if !strings.Contains(c.CapTruncation.Reason, other.CapTruncation.Reason) {
			c.CapTruncation.Reason += "; " + other.CapTruncation.Reason
		}
	}

	for _, gap := range other.GraphCoverageGaps {
		c.PushCoverageGap(gap)
	}
	for _, file := range other.CallBlindFiles {
		c.PushCallBlindFile(file)
	}
	for _, target := range other.UnmatchedTargets {
		c.PushUnmatchedTarget(target)
	}

	if other.UnresolvedNamesakes.Present {
		c.UnresolvedNamesakes.Present = true
		c.UnresolvedNamesakes.Count += other.UnresolvedNamesakes.Count
		if other.UnresolvedNamesakes.Truncated != nil && *other.UnresolvedNamesakes.Truncated {
			t := true
			c.UnresolvedNamesakes.Truncated = &t
		}
	}

	if other.Resolution.Status == ResolutionUnavailable {
		if c.Resolution.Status != ResolutionUnavailable {
			c.Resolution = other.Resolution
		} else if other.Resolution.Reason != "" && !strings.Contains(c.Resolution.Reason, other.Resolution.Reason) {
			if c.Resolution.Reason == "" {
				c.Resolution.Reason = other.Resolution.Reason
			} else {
				c.Resolution.Reason += "; " + other.Resolution.Reason
			}
		}
	}
}

// MergeStatus folds index-level status facts (freshness, generation, pending,
// quarantined, degraded_reason) into the envelope.
func (c *CompletenessEnvelope) MergeStatus(status *Status) {
	if status == nil {
		return
	}
	c.Normalize()
	if status.GenerationID > 0 {
		g := status.GenerationID
		c.Staleness.GenerationID = &g
	}
	if !status.IsFresh {
		f := false
		c.Staleness.Fresh = &f
		if c.Staleness.Reason == "" {
			c.Staleness.Reason = "the index is older than the working tree"
		}
	} else if c.Staleness.Fresh == nil {
		t := true
		c.Staleness.Fresh = &t
	}
	if status.PendingCount > 0 {
		p := uint64(status.PendingCount)
		c.Staleness.PendingCount = &p
	}
	if status.Quarantined > 0 {
		q := uint64(status.Quarantined)
		c.Staleness.QuarantinedCount = &q
	}
	if status.DegradedReason != nil && strings.TrimSpace(*status.DegradedReason) != "" {
		c.PushCoverageGap(*status.DegradedReason)
	}
	for _, gap := range statusCoverageGapSummaries(status.CoverageGaps) {
		c.PushCoverageGap(gap)
	}
}

// statusCoverageGapSummaries extracts deterministic gap labels from a Status
// coverage_gaps map whenever any bucket reports a non-zero total.
func statusCoverageGapSummaries(gaps map[string]any) []string {
	if len(gaps) == 0 {
		return nil
	}
	keys := make([]string, 0, len(gaps))
	for k := range gaps {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	var out []string
	for _, k := range keys {
		bucket, ok := gaps[k].(map[string]any)
		if !ok {
			continue
		}
		var total int64
		switch v := bucket["total"].(type) {
		case float64:
			total = int64(v)
		case int:
			total = int64(v)
		case int64:
			total = v
		}
		if total > 0 {
			out = append(out, fmt.Sprintf("coverage_gaps.%s: %d file(s)", k, total))
		}
	}
	return out
}

// extractCompletenessFromRaw extracts a CompletenessEnvelope from a JSON object
// that carries a `"completeness"` field, falling back to legacy fields if absent.
func extractCompletenessFromRaw(raw json.RawMessage) CompletenessEnvelope {
	env := CleanCompleteness()
	if len(raw) == 0 {
		return env
	}
	var probe struct {
		Completeness   *CompletenessEnvelope `json:"completeness"`
		Hidden         int                   `json:"hidden"`
		Truncated      bool                  `json:"truncated"`
		WalkIncomplete string                `json:"walk_incomplete"`
	}
	if err := json.Unmarshal(raw, &probe); err != nil {
		return env
	}
	if probe.Completeness != nil {
		env = *probe.Completeness
		env.Normalize()
		return env
	}
	if probe.Truncated || probe.Hidden > 0 {
		env.CapTruncation.Truncated = true
		if probe.Hidden > 0 {
			h := probe.Hidden
			env.CapTruncation.Hidden = &h
		}
	}
	if probe.WalkIncomplete != "" {
		env.PushCoverageGap(probe.WalkIncomplete)
	}
	return env
}
