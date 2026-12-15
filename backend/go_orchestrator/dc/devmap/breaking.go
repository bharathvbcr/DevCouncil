package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
)

const BreakingCheckSchemaVersion = "dc.breaking_check/v1"

// BreakingCheckReport is the decoded JSON output of `devmap breaking-check --json`
// produced by the shared `dc-breaking-check` Rust crate.
type BreakingCheckReport struct {
	Schema                       string                   `json:"schema"`
	BaseSHA                      string                   `json:"base_sha"`
	HeadSHA                      string                   `json:"head_sha"`
	GenerationID                 *uint32                  `json:"generation_id"`
	Verdict                      string                   `json:"verdict"`
	BlockingCount                int                      `json:"blocking_count"`
	AdvisoryCount                int                      `json:"advisory_count"`
	BrokenCallersCount           int                      `json:"broken_callers_count"`
	TransitiveBrokenCallersCount int                      `json:"transitive_broken_callers_count"`
	UpdatedCallersCount          int                      `json:"updated_callers_count"`
	RouteMismatchesCount         int                      `json:"route_mismatches_count"`
	APIImpactHighRiskCount       int                      `json:"api_impact_high_risk_count"`
	Findings                     []BreakingFinding        `json:"findings"`
	Degraded                     []BreakingDegradedReason `json:"degraded"`
	CacheStats                   BreakingCacheStats       `json:"cache_stats"`
}

// BreakingFinding is one structured breaking-change finding from `dc-breaking-check`.
type BreakingFinding struct {
	ID                      string `json:"id"`
	Kind                    string `json:"kind"`
	Severity                string `json:"severity"`
	Blocking                bool   `json:"blocking"`
	FilePath                string `json:"file_path"`
	Line                    int    `json:"line"`
	SymbolName              string `json:"symbol_name"`
	DirectBrokenCallers     int    `json:"direct_broken_callers"`
	TransitiveBrokenCallers int    `json:"transitive_broken_callers"`
	UpdatedCallers          int    `json:"updated_callers"`
	Summary                 string `json:"summary"`
}

// BreakingDegradedReason is one fail-closed degradation emitted by `dc-breaking-check`.
type BreakingDegradedReason struct {
	Code    string `json:"code"`
	Path    string `json:"path,omitempty"`
	Message string `json:"message"`
}

// BreakingCacheStats holds cache hit/miss telemetry from `dc-breaking-check`.
type BreakingCacheStats struct {
	RangeCacheHit         bool   `json:"range_cache_hit"`
	FileCacheHits         int    `json:"file_cache_hits"`
	FileCacheMisses       int    `json:"file_cache_misses"`
	FilesEvaluated        int    `json:"files_evaluated"`
	FilesSkippedUnchanged int    `json:"files_skipped_unchanged"`
	ExtractorMode         string `json:"extractor_mode"`
}

// DecodeBreakingCheck strictly validates and decodes a `dc.breaking_check/v1` payload.
func DecodeBreakingCheck(raw []byte) (*BreakingCheckReport, error) {
	if len(raw) > maxBlastBytes {
		return nil, fmt.Errorf("devmap breaking-check document exceeds %d bytes", maxBlastBytes)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap breaking-check did not return a JSON object")
	}
	var rep BreakingCheckReport
	if err := json.Unmarshal(trimmed, &rep); err != nil {
		return nil, fmt.Errorf("decode devmap breaking-check: %w", err)
	}
	if rep.Schema != BreakingCheckSchemaVersion {
		return nil, fmt.Errorf("unexpected breaking-check schema %q (want %q)", rep.Schema, BreakingCheckSchemaVersion)
	}
	switch rep.Verdict {
	case "pass", "blocking", "degraded":
	default:
		return nil, fmt.Errorf("unknown breaking-check verdict %q", rep.Verdict)
	}
	return &rep, nil
}

// BreakingCheck runs `devmap breaking-check --base=<base> --head=<head>` against the repository.
func (c *Client) BreakingCheck(ctx context.Context, base, head string) (*BreakingCheckReport, error) {
	for name, rev := range map[string]string{"--base": base, "--head": head} {
		if rev == "" || strings.HasPrefix(rev, "-") || strings.ContainsAny(rev, "\x00\r\n") {
			return nil, fmt.Errorf("breaking-check %s needs a revision, got %q", name, rev)
		}
	}
	out, err := c.invoke(ctx, c.Timeout, nil, "breaking-check", "--base="+base, "--head="+head)
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		return nil, out.failure("breaking-check")
	}
	return DecodeBreakingCheck(out.stdout)
}
