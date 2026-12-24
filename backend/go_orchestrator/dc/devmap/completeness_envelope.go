package devmap

import (
	"encoding/json"
	"fmt"
	"sort"
	"strings"
)

// CompletenessEnvelopeSchemaVersion is the current schema version of
// DevMapCompletenessEnvelope shared between Go orchestrators and
// rust/dc-evidence. v2 unifies walk_incomplete to ["string", "null"]; v1
// boolean payloads remain readable via UnmarshalJSON for historical replay.
const CompletenessEnvelopeSchemaVersion = 2

// WalkIncompleteReason returns a non-empty reason pointer suitable for
// DevMapCompletenessEnvelope.WalkIncomplete. Blank inputs fall back to
// "walk_incomplete".
func WalkIncompleteReason(reason string) *string {
	trimmed := strings.TrimSpace(reason)
	if trimmed == "" {
		trimmed = "walk_incomplete"
	}
	return &trimmed
}

// Canonical observation fact keys serialized for deterministic replay in
// rust/dc-evidence.
const (
	FactCompletenessSchemaVersion   = "devmap.completeness.schema_version"
	FactCompletenessComplete        = "devmap.completeness.complete"
	FactCompletenessWalkIncomplete  = "devmap.completeness.walk_incomplete"
	FactCompletenessTruncated       = "devmap.completeness.truncated"
	FactCompletenessStale           = "devmap.completeness.stale"
	FactCompletenessDegradedReasons = "devmap.completeness.degraded_reasons"
	FactCompletenessUnattributed    = "devmap.completeness.unattributed"
)

// CompletenessUnattributed records a repository path whose changes could not
// be attributed to an indexed symbol.
type CompletenessUnattributed struct {
	Path   string `json:"path"`
	Reason string `json:"reason"`
	Status string `json:"status,omitempty"`
}

// DevMapCompletenessEnvelope is the canonical, versioned, fail-closed
// completeness contract shared across DevMap query consumers (`verify`,
// `prslice`, `prgate`) and Rust evidence replay (`rust/dc-evidence`).
type DevMapCompletenessEnvelope struct {
	SchemaVersion   int                        `json:"schema_version"`
	Complete        bool                       `json:"complete"`
	WalkIncomplete  *string                    `json:"walk_incomplete"`
	Truncated       bool                       `json:"truncated"`
	Stale           bool                       `json:"stale"`
	DegradedReasons []string                   `json:"degraded_reasons"`
	Unattributed    []CompletenessUnattributed `json:"unattributed,omitempty"`
}

// IsWalkIncomplete reports whether the envelope carries a non-empty
// walk_incomplete reason.
func (e DevMapCompletenessEnvelope) IsWalkIncomplete() bool {
	return e.WalkIncomplete != nil && strings.TrimSpace(*e.WalkIncomplete) != ""
}

func (e *DevMapCompletenessEnvelope) markWalkIncomplete(reason string) {
	if e.IsWalkIncomplete() {
		return
	}
	e.WalkIncomplete = WalkIncompleteReason(reason)
}

// UnmarshalJSON decodes both v2 envelopes (walk_incomplete as string|null) and
// legacy v1 envelopes (walk_incomplete as boolean) so historical provenance
// logs continue to replay cleanly.
func (e *DevMapCompletenessEnvelope) UnmarshalJSON(data []byte) error {
	var raw struct {
		SchemaVersion   int                        `json:"schema_version"`
		Complete        bool                       `json:"complete"`
		WalkIncomplete  json.RawMessage            `json:"walk_incomplete"`
		Truncated       bool                       `json:"truncated"`
		Stale           bool                       `json:"stale"`
		DegradedReasons []string                   `json:"degraded_reasons"`
		Unattributed    []CompletenessUnattributed `json:"unattributed,omitempty"`
	}
	if err := json.Unmarshal(data, &raw); err != nil {
		return err
	}
	e.SchemaVersion = raw.SchemaVersion
	e.Complete = raw.Complete
	e.Truncated = raw.Truncated
	e.Stale = raw.Stale
	e.DegradedReasons = raw.DegradedReasons
	e.Unattributed = raw.Unattributed
	e.WalkIncomplete = nil

	trimmed := strings.TrimSpace(string(raw.WalkIncomplete))
	if trimmed == "" || trimmed == "null" {
		return nil
	}
	var s string
	if err := json.Unmarshal(raw.WalkIncomplete, &s); err == nil {
		if strings.TrimSpace(s) != "" {
			e.WalkIncomplete = &s
		}
		return nil
	}
	var b bool
	if err := json.Unmarshal(raw.WalkIncomplete, &b); err == nil {
		if raw.SchemaVersion >= 2 {
			return fmt.Errorf("v2 completeness envelope walk_incomplete must be string or null, not boolean")
		}
		if b {
			e.WalkIncomplete = WalkIncompleteReason("walk_incomplete")
		}
		return nil
	}
	return fmt.Errorf("walk_incomplete must be string or null (or legacy v1 bool), got %s", trimmed)
}

// Normalize canonicalizes slices and enforces the fail-closed Complete
// invariant on the envelope.
func (e *DevMapCompletenessEnvelope) Normalize() {
	if e.SchemaVersion <= 0 {
		e.SchemaVersion = CompletenessEnvelopeSchemaVersion
	}
	if e.WalkIncomplete != nil && strings.TrimSpace(*e.WalkIncomplete) == "" {
		e.WalkIncomplete = nil
	}
	e.DegradedReasons = uniqueSortedEnvelopeStrings(e.DegradedReasons)
	e.Unattributed = uniqueSortedUnattributed(e.Unattributed)
	if e.DegradedReasons == nil {
		e.DegradedReasons = []string{}
	}
	if e.IsWalkIncomplete() || e.Truncated || e.Stale || len(e.DegradedReasons) > 0 || len(e.Unattributed) > 0 {
		e.Complete = false
	}
}

// ObservationFacts serializes the envelope into canonical Observation.facts
// entries compatible with rust/dc-evidence::diagnostics::extract_completeness_envelope.
func (e DevMapCompletenessEnvelope) ObservationFacts() map[string]any {
	norm := e
	norm.Normalize()
	reasons := make([]string, len(norm.DegradedReasons))
	copy(reasons, norm.DegradedReasons)
	unattrib := make([]map[string]any, 0, len(norm.Unattributed))
	for _, u := range norm.Unattributed {
		entry := map[string]any{
			"path":   u.Path,
			"reason": u.Reason,
		}
		if u.Status != "" {
			entry["status"] = u.Status
		}
		unattrib = append(unattrib, entry)
	}
	var walkIncomplete any
	if norm.IsWalkIncomplete() {
		walkIncomplete = *norm.WalkIncomplete
	}
	return map[string]any{
		FactCompletenessSchemaVersion:   norm.SchemaVersion,
		FactCompletenessComplete:        norm.Complete,
		FactCompletenessWalkIncomplete:  walkIncomplete,
		FactCompletenessTruncated:       norm.Truncated,
		FactCompletenessStale:           norm.Stale,
		FactCompletenessDegradedReasons: reasons,
		FactCompletenessUnattributed:    unattrib,
	}
}

// MergeCompletenessEnvelopes combines one or more envelopes fail-closed.
// An empty input returns a clean complete envelope.
func MergeCompletenessEnvelopes(envs ...DevMapCompletenessEnvelope) DevMapCompletenessEnvelope {
	out := DevMapCompletenessEnvelope{
		SchemaVersion:   CompletenessEnvelopeSchemaVersion,
		Complete:        true,
		DegradedReasons: []string{},
	}
	for _, env := range envs {
		norm := env
		norm.Normalize()
		if !norm.Complete {
			out.Complete = false
		}
		if norm.IsWalkIncomplete() {
			out.markWalkIncomplete(*norm.WalkIncomplete)
		}
		if norm.Truncated {
			out.Truncated = true
		}
		if norm.Stale {
			out.Stale = true
		}
		out.DegradedReasons = append(out.DegradedReasons, norm.DegradedReasons...)
		out.Unattributed = append(out.Unattributed, norm.Unattributed...)
	}
	out.Normalize()
	return out
}

// CompletenessEnvelopeFromBlast converts a DevMap Blast response into a
// fail-closed DevMapCompletenessEnvelope via Blast.ClassifyCompleteness().
func CompletenessEnvelopeFromBlast(blast *Blast) DevMapCompletenessEnvelope {
	if blast == nil {
		env := DevMapCompletenessEnvelope{
			SchemaVersion:   CompletenessEnvelopeSchemaVersion,
			Complete:        false,
			WalkIncomplete:  WalkIncompleteReason("blast_unavailable"),
			DegradedReasons: []string{"blast_unavailable"},
		}
		env.Normalize()
		return env
	}
	return CompletenessEnvelopeFromBlastClassification(blast.Complete, blast.ClassifyCompleteness())
}

// CompletenessEnvelopeFromBlastClassification converts a BlastClassification
// into a fail-closed DevMapCompletenessEnvelope, failing closed on
// UnattributedMismatch, !complete, cap limits, hard failures, and any unknown
// signal kinds.
func CompletenessEnvelopeFromBlastClassification(complete bool, cls BlastClassification) DevMapCompletenessEnvelope {
	env := DevMapCompletenessEnvelope{
		SchemaVersion:   CompletenessEnvelopeSchemaVersion,
		Complete:        complete,
		DegradedReasons: []string{},
	}
	if cls.UnattributedMismatch {
		env.Complete = false
		env.markWalkIncomplete("blast_unattributed_mismatch")
		env.DegradedReasons = append(env.DegradedReasons, "blast_unattributed_mismatch")
		env.Normalize()
		return env
	}

	for _, sig := range cls.Signals {
		switch sig.Kind {
		case BlastSignalKindImpactIncomplete:
			env.markWalkIncomplete("blast_impact_incomplete")
			env.Truncated = true
			env.DegradedReasons = append(env.DegradedReasons, "blast_impact_incomplete")
		case BlastSignalKindTestsIncomplete:
			env.markWalkIncomplete("blast_affected_tests_incomplete")
			env.Truncated = true
			env.DegradedReasons = append(env.DegradedReasons, "blast_affected_tests_incomplete")
		case BlastSignalKindPartialCoverage:
			env.markWalkIncomplete("blast_partial_coverage")
			env.Truncated = true
			env.DegradedReasons = append(env.DegradedReasons, "blast_partial_coverage")
		case BlastSignalKindResultTruncated:
			env.markWalkIncomplete("blast_result_truncated")
			env.Truncated = true
			env.DegradedReasons = append(env.DegradedReasons, "blast_result_truncated")
		case BlastSignalKindOwnersUnavailable:
			env.DegradedReasons = append(env.DegradedReasons, "blast_owners_unavailable")
		case BlastSignalKindOutsideEverySymbol:
			env.Unattributed = append(env.Unattributed, CompletenessUnattributed{
				Path:   sig.Path,
				Reason: string(sig.Kind),
				Status: sig.Status,
			})
			env.DegradedReasons = append(env.DegradedReasons, "blast_outside_every_symbol")
		case BlastSignalKindNoPostImageBinary:
			env.Unattributed = append(env.Unattributed, CompletenessUnattributed{
				Path:   sig.Path,
				Reason: string(sig.Kind),
				Status: sig.Status,
			})
			env.DegradedReasons = append(env.DegradedReasons, "blast_no_post_image_binary")
		case BlastSignalKindNoPostImageLines:
			env.markWalkIncomplete("blast_no_post_image_lines")
			env.Unattributed = append(env.Unattributed, CompletenessUnattributed{
				Path:   sig.Path,
				Reason: string(sig.Kind),
				Status: sig.Status,
			})
			env.DegradedReasons = append(env.DegradedReasons, "blast_no_post_image_lines")
		case BlastSignalKindFileDeleted,
			BlastSignalKindFileRenamed,
			BlastSignalKindFileNotIndexed,
			BlastSignalKindBasisMismatch,
			BlastSignalKindContentUnavailable,
			BlastSignalKindBeyondEndOfFile:
			env.markWalkIncomplete("blast_" + string(sig.Kind))
			env.Unattributed = append(env.Unattributed, CompletenessUnattributed{
				Path:   sig.Path,
				Reason: string(sig.Kind),
				Status: sig.Status,
			})
			env.DegradedReasons = append(env.DegradedReasons, "blast_"+string(sig.Kind))
		case BlastSignalKindIncompleteUnexplained:
			env.markWalkIncomplete("blast_incomplete_unexplained")
			env.DegradedReasons = append(env.DegradedReasons, "blast_incomplete_unexplained")
		case BlastSignalKindUnknownUnattributed:
			reason := strings.TrimSpace(sig.RawKind)
			if reason == "" {
				reason = string(BlastSignalKindUnknownUnattributed)
			}
			env.markWalkIncomplete("blast_unknown_unattributed:" + reason)
			env.Unattributed = append(env.Unattributed, CompletenessUnattributed{
				Path:   sig.Path,
				Reason: reason,
				Status: sig.Status,
			})
			env.DegradedReasons = append(env.DegradedReasons, "blast_unknown_unattributed:"+reason)
		case BlastSignalKindUnknownUnavailable:
			raw := strings.TrimSpace(sig.RawKind)
			if raw == "" {
				raw = string(BlastSignalKindUnknownUnavailable)
			}
			env.markWalkIncomplete("blast_unknown_unavailable:" + raw)
			env.DegradedReasons = append(env.DegradedReasons, "blast_unknown_unavailable:"+raw)
		default:
			// Fail closed on any unrecognized signal kind.
			raw := strings.TrimSpace(sig.RawKind)
			if raw == "" {
				raw = strings.TrimSpace(string(sig.Kind))
			}
			if raw == "" {
				raw = "unknown"
			}
			env.markWalkIncomplete("blast_unknown_signal:" + raw)
			env.DegradedReasons = append(env.DegradedReasons, "blast_unknown_signal:"+raw)
		}
	}

	if !complete && len(env.DegradedReasons) == 0 && len(env.Unattributed) == 0 {
		env.markWalkIncomplete("blast_incomplete_unexplained")
		env.DegradedReasons = append(env.DegradedReasons, "blast_incomplete_unexplained")
	}
	env.Normalize()
	return env
}

// CompletenessEnvelopeFromStatus converts a DevMap Status response into a
// fail-closed DevMapCompletenessEnvelope.
func CompletenessEnvelopeFromStatus(status *Status) DevMapCompletenessEnvelope {
	if status == nil {
		env := DevMapCompletenessEnvelope{
			SchemaVersion:   CompletenessEnvelopeSchemaVersion,
			Complete:        false,
			WalkIncomplete:  WalkIncompleteReason("status_unavailable"),
			Stale:           true,
			DegradedReasons: []string{"status_unavailable"},
		}
		env.Normalize()
		return env
	}
	env := DevMapCompletenessEnvelope{
		SchemaVersion:   CompletenessEnvelopeSchemaVersion,
		Complete:        true,
		DegradedReasons: []string{},
	}
	if status.GenerationID <= 0 || status.NodeCount <= 0 {
		env.markWalkIncomplete("index_uninitialized")
		env.DegradedReasons = append(env.DegradedReasons, "index_uninitialized")
	}
	if !status.IsFresh {
		env.Stale = true
		env.markWalkIncomplete("index_stale")
		env.DegradedReasons = append(env.DegradedReasons, "index_stale")
	}
	if status.PendingCount > 0 {
		env.Stale = true
		env.markWalkIncomplete("index_pending_updates")
		env.DegradedReasons = append(env.DegradedReasons, "index_pending_updates")
	}
	if status.Quarantined > 0 {
		env.markWalkIncomplete("index_quarantined_files")
		env.DegradedReasons = append(env.DegradedReasons, "index_quarantined_files")
	}
	if status.DegradedReason != nil && strings.TrimSpace(*status.DegradedReason) != "" {
		reason := "index_degraded:" + strings.TrimSpace(*status.DegradedReason)
		env.markWalkIncomplete(reason)
		env.DegradedReasons = append(env.DegradedReasons, reason)
	}
	if hasNonEmptyCoverageGaps(status.CoverageGaps) {
		env.markWalkIncomplete("index_coverage_gaps")
		env.DegradedReasons = append(env.DegradedReasons, "index_coverage_gaps")
	}
	env.Normalize()
	return env
}

// CompletenessEnvelopeFromAdvancedResult converts a DevMap AdvancedResult
// (such as `devmap explore` or `devmap affected`) into a fail-closed
// DevMapCompletenessEnvelope by combining Status checks with recursive JSON
// inspection of walk_incomplete, truncated, hidden, stale, degraded,
// resolution, incomplete_reason, and partial_parse fields.
func CompletenessEnvelopeFromAdvancedResult(res AdvancedResult) DevMapCompletenessEnvelope {
	var envs []DevMapCompletenessEnvelope
	if res.Index != nil {
		envs = append(envs, CompletenessEnvelopeFromStatus(res.Index))
	}
	dataEnv := DevMapCompletenessEnvelope{
		SchemaVersion:   CompletenessEnvelopeSchemaVersion,
		Complete:        true,
		DegradedReasons: []string{},
	}
	if len(strings.TrimSpace(string(res.Data))) == 0 {
		dataEnv.markWalkIncomplete("advanced_payload_empty")
		dataEnv.DegradedReasons = append(dataEnv.DegradedReasons, "advanced_payload_empty")
		dataEnv.Normalize()
		envs = append(envs, dataEnv)
		return MergeCompletenessEnvelopes(envs...)
	}
	var doc map[string]any
	if err := json.Unmarshal(res.Data, &doc); err != nil || doc == nil {
		dataEnv.markWalkIncomplete("advanced_payload_invalid")
		dataEnv.DegradedReasons = append(dataEnv.DegradedReasons, "advanced_payload_invalid")
		dataEnv.Normalize()
		envs = append(envs, dataEnv)
		return MergeCompletenessEnvelopes(envs...)
	}
	inspectAdvancedCompleteness(doc, &dataEnv)
	dataEnv.Normalize()
	envs = append(envs, dataEnv)
	return MergeCompletenessEnvelopes(envs...)
}

func inspectAdvancedCompleteness(m map[string]any, env *DevMapCompletenessEnvelope) {
	if m == nil {
		return
	}
	switch v := m["walk_incomplete"].(type) {
	case bool:
		if v {
			env.markWalkIncomplete("walk_incomplete")
			env.DegradedReasons = append(env.DegradedReasons, "walk_incomplete")
		}
	case string:
		if trimmed := strings.TrimSpace(v); trimmed != "" {
			env.markWalkIncomplete(trimmed)
			env.DegradedReasons = append(env.DegradedReasons, "walk_incomplete:"+trimmed)
		}
	}
	if trunc, ok := m["truncated"].(bool); ok && trunc {
		env.Truncated = true
		env.DegradedReasons = append(env.DegradedReasons, "truncated")
	}
	if hidden, ok := m["hidden"].(float64); ok && hidden > 0 {
		env.Truncated = true
		env.DegradedReasons = append(env.DegradedReasons, "hidden_results")
	}
	if stale, ok := m["stale"].(bool); ok && stale {
		env.Stale = true
		env.markWalkIncomplete("stale")
		env.DegradedReasons = append(env.DegradedReasons, "stale")
	}
	switch v := m["degraded"].(type) {
	case bool:
		if v {
			env.markWalkIncomplete("degraded")
			env.DegradedReasons = append(env.DegradedReasons, "degraded")
		}
	case string:
		if trimmed := strings.TrimSpace(v); trimmed != "" {
			env.markWalkIncomplete("degraded:" + trimmed)
			env.DegradedReasons = append(env.DegradedReasons, "degraded:"+trimmed)
		}
	case []any:
		if len(v) > 0 {
			env.markWalkIncomplete("degraded")
			added := false
			for _, elem := range v {
				if s, ok := elem.(string); ok && strings.TrimSpace(s) != "" {
					env.DegradedReasons = append(env.DegradedReasons, "degraded:"+strings.TrimSpace(s))
					added = true
				}
			}
			if !added {
				env.DegradedReasons = append(env.DegradedReasons, "degraded")
			}
		}
	}
	if dr, ok := m["degraded_reason"].(string); ok && strings.TrimSpace(dr) != "" {
		env.markWalkIncomplete("degraded:" + strings.TrimSpace(dr))
		env.DegradedReasons = append(env.DegradedReasons, "degraded:"+strings.TrimSpace(dr))
	}
	if drs, ok := m["degraded_reasons"].([]any); ok && len(drs) > 0 {
		env.markWalkIncomplete("degraded")
		added := false
		for _, elem := range drs {
			if s, ok := elem.(string); ok && strings.TrimSpace(s) != "" {
				env.DegradedReasons = append(env.DegradedReasons, "degraded:"+strings.TrimSpace(s))
				added = true
			}
		}
		if !added {
			env.DegradedReasons = append(env.DegradedReasons, "degraded")
		}
	}
	if inc, ok := m["incomplete_reason"].(string); ok && strings.TrimSpace(inc) != "" {
		env.markWalkIncomplete("incomplete:" + strings.TrimSpace(inc))
		env.DegradedReasons = append(env.DegradedReasons, "incomplete:"+strings.TrimSpace(inc))
	}
	if res, ok := m["resolution"]; ok && isResolutionUnavailable(res) {
		env.markWalkIncomplete("resolution_unavailable")
		env.DegradedReasons = append(env.DegradedReasons, "resolution_unavailable")
	}
	for _, key := range []string{"partial_parse", "partial_parse_files"} {
		if raw, ok := m[key]; ok && hasNonEmptyValue(raw) {
			env.markWalkIncomplete("partial_parse")
			env.DegradedReasons = append(env.DegradedReasons, "partial_parse")
		}
	}

	for _, key := range []string{
		"definitions", "callers", "callees", "blast_radius", "layers",
		"tests", "items", "symbols", "nodes", "related_tests", "groups",
	} {
		child, ok := m[key]
		if !ok {
			continue
		}
		switch typed := child.(type) {
		case map[string]any:
			inspectAdvancedCompleteness(typed, env)
		case []any:
			for _, elem := range typed {
				if sub, ok := elem.(map[string]any); ok {
					inspectAdvancedCompleteness(sub, env)
				}
			}
		}
	}
}

// CompletenessEnvelopeFromDiagnostics converts a DevMap Diagnostics envelope
// (and optional fetch error) into a fail-closed DevMapCompletenessEnvelope.
func CompletenessEnvelopeFromDiagnostics(diag *Diagnostics, diagErr error) DevMapCompletenessEnvelope {
	env := DevMapCompletenessEnvelope{
		SchemaVersion:   CompletenessEnvelopeSchemaVersion,
		Complete:        true,
		DegradedReasons: []string{},
	}
	if diagErr != nil {
		env.markWalkIncomplete("diagnostics_unavailable")
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_unavailable")
		env.Normalize()
		return env
	}
	if diag == nil {
		env.markWalkIncomplete("diagnostics_missing")
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_missing")
		env.Normalize()
		return env
	}
	if strings.Contains(string(diag.Resolution), "Unavailable") {
		env.markWalkIncomplete("diagnostics_unavailable")
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_unavailable")
	}
	if strings.TrimSpace(diag.Dead.WalkIncomplete) != "" {
		env.markWalkIncomplete(diag.Dead.WalkIncomplete)
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_dead_incomplete")
	}
	if strings.TrimSpace(diag.Dead.DeadClustersIncomplete) != "" {
		env.markWalkIncomplete(diag.Dead.DeadClustersIncomplete)
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_dead_clusters_incomplete")
	}
	if diag.Dead.DeadClustersTruncated > 0 || diag.Dead.Truncated {
		env.Truncated = true
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_dead_truncated")
	}
	if strings.TrimSpace(diag.Unwired.IncompleteReason) != "" {
		env.markWalkIncomplete(diag.Unwired.IncompleteReason)
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_unwired_incomplete")
	}
	if strings.TrimSpace(diag.Clones.Groups.WalkIncomplete) != "" {
		env.markWalkIncomplete(diag.Clones.Groups.WalkIncomplete)
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_clones_incomplete")
	}
	if diag.Clones.Groups.Truncated || diag.Clones.Groups.Hidden > 0 {
		env.Truncated = true
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_clones_incomplete")
	}
	gi := diag.GraphIntel
	if strings.TrimSpace(gi.IncompleteReason) != "" || !gi.HotspotsComputed {
		env.markWalkIncomplete("diagnostics_graph_intel_incomplete")
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_graph_intel_incomplete")
	}
	if gi.GodNodesTruncated || gi.CircularImportsTruncated || gi.HotspotsTruncated || gi.HotspotsChurnTruncated {
		env.Truncated = true
		env.DegradedReasons = append(env.DegradedReasons, "diagnostics_graph_intel_incomplete")
	}
	env.Normalize()
	return env
}

func hasNonEmptyCoverageGaps(gaps map[string]any) bool {
	if len(gaps) == 0 {
		return false
	}
	for _, v := range gaps {
		if hasNonEmptyValue(v) {
			return true
		}
	}
	return false
}

func hasNonEmptyValue(v any) bool {
	switch typed := v.(type) {
	case nil:
		return false
	case bool:
		return typed
	case string:
		return strings.TrimSpace(typed) != ""
	case float64:
		return typed > 0
	case []any:
		return len(typed) > 0
	case map[string]any:
		return len(typed) > 0
	default:
		return true
	}
}

func isResolutionUnavailable(v any) bool {
	switch typed := v.(type) {
	case string:
		return strings.EqualFold(strings.TrimSpace(typed), "unavailable")
	case map[string]any:
		_, ok := typed["Unavailable"]
		return ok
	default:
		return false
	}
}

func uniqueSortedEnvelopeStrings(in []string) []string {
	if len(in) == 0 {
		return []string{}
	}
	seen := make(map[string]struct{}, len(in))
	out := make([]string, 0, len(in))
	for _, s := range in {
		s = strings.TrimSpace(s)
		if s == "" {
			continue
		}
		if _, dup := seen[s]; dup {
			continue
		}
		seen[s] = struct{}{}
		out = append(out, s)
	}
	sort.Strings(out)
	return out
}

func uniqueSortedUnattributed(in []CompletenessUnattributed) []CompletenessUnattributed {
	if len(in) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(in))
	out := make([]CompletenessUnattributed, 0, len(in))
	for _, u := range in {
		key := fmt.Sprintf("%s\x00%s\x00%s", u.Path, u.Reason, u.Status)
		if _, dup := seen[key]; dup {
			continue
		}
		seen[key] = struct{}{}
		out = append(out, u)
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].Path != out[j].Path {
			return out[i].Path < out[j].Path
		}
		if out[i].Reason != out[j].Reason {
			return out[i].Reason < out[j].Reason
		}
		return out[i].Status < out[j].Status
	})
	return out
}
