package prgate

import (
	"encoding/json"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const stateMarkerVersion = 1

// FormatStateMarker encodes a privacy-safe HTML comment carrying PR Gate
// incremental review state. Returns ("", false) unless LastReviewedSHA is a
// valid non-zero 40-hex commit SHA (and MergeBaseSHA, if set, is also valid).
func FormatStateMarker(s StateMarker) (string, bool) {
	if !gitrev.IsSHA40(s.LastReviewedSHA) || gitrev.IsZeroSHA(s.LastReviewedSHA) {
		return "", false
	}
	if s.MergeBaseSHA != "" && (!gitrev.IsSHA40(s.MergeBaseSHA) || gitrev.IsZeroSHA(s.MergeBaseSHA)) {
		return "", false
	}
	s.Version = stateMarkerVersion
	raw, err := json.Marshal(s)
	if err != nil {
		return "", false
	}
	return StateMarkerPrefix + string(raw) + StateMarkerSuffix, true
}

// ParseStateMarker extracts and validates a PR Gate StateMarker embedded in a
// Check Run summary or bot-authored sticky PR comment.
func ParseStateMarker(text string) (StateMarker, bool) {
	start := strings.Index(text, StateMarkerPrefix)
	if start < 0 {
		return StateMarker{}, false
	}
	rest := text[start+len(StateMarkerPrefix):]
	end := strings.Index(rest, StateMarkerSuffix)
	if end < 0 {
		return StateMarker{}, false
	}
	payload := strings.TrimSpace(rest[:end])
	if payload == "" || len(payload) > 512 {
		return StateMarker{}, false
	}
	var m StateMarker
	if err := json.Unmarshal([]byte(payload), &m); err != nil {
		return StateMarker{}, false
	}
	if m.Version != stateMarkerVersion {
		return StateMarker{}, false
	}
	if !gitrev.IsSHA40(m.LastReviewedSHA) || gitrev.IsZeroSHA(m.LastReviewedSHA) {
		return StateMarker{}, false
	}
	if m.MergeBaseSHA != "" && (!gitrev.IsSHA40(m.MergeBaseSHA) || gitrev.IsZeroSHA(m.MergeBaseSHA)) {
		return StateMarker{}, false
	}
	return m, true
}

// CanEmitStateMarker reports whether this report represents a clean,
// non-degraded, passing evaluation eligible to advance last_reviewed_sha.
// Fail-closed: degraded, error, skipped, or blocked reports NEVER emit a
// last_reviewed_sha marker.
func (r Report) CanEmitStateMarker() bool {
	if r.Outcome != OutcomeSuccess {
		return false
	}
	if r.Summary.BlockingFindings > 0 || r.Summary.Degraded > 0 {
		return false
	}
	if len(r.Degraded) > 0 || r.Blast.Error || len(r.Blast.Degraded) > 0 {
		return false
	}
	if !gitrev.IsSHA40(r.HeadSHA) || gitrev.IsZeroSHA(r.HeadSHA) {
		return false
	}
	return true
}

// StateMarkerForReport builds the StateMarker for a clean passing report.
func (r Report) StateMarkerForReport() (StateMarker, bool) {
	if !r.CanEmitStateMarker() {
		return StateMarker{}, false
	}
	mergeBase := r.MergeBaseSHA
	if !gitrev.IsSHA40(mergeBase) || gitrev.IsZeroSHA(mergeBase) {
		mergeBase = ""
	}
	return StateMarker{
		Version:         stateMarkerVersion,
		LastReviewedSHA: r.HeadSHA,
		MergeBaseSHA:    mergeBase,
	}, true
}
