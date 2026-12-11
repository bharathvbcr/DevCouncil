package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"
)

const maxDiffCheckBytes = defaultMaxOutput

// DiffCheck is the typed payload of `devmap diff-check --since <rev> --json`.
type DiffCheck struct {
	Change                string              `json:"change"`
	BaseSHA               string              `json:"base_sha"`
	HeadSHA               string              `json:"head_sha"`
	Complete              bool                `json:"complete"`
	Cancelled             bool                `json:"cancelled"`
	FilesTotal            int                 `json:"files_total"`
	FilesChecked          int                 `json:"files_checked"`
	FilesSkippedNonSource int                 `json:"files_skipped_non_source"`
	Findings              []DiffCheckFinding  `json:"findings"`
	Degraded              []DiffCheckDegraded `json:"degraded"`
}

// DiffCheckCaller is one confident caller broken by a removed or re-declared symbol.
type DiffCheckCaller struct {
	TargetSymbol string  `json:"target_symbol"`
	CallerFile   string  `json:"caller_file"`
	CallerSymbol string  `json:"caller_symbol"`
	Confidence   float64 `json:"confidence"`
}

// DiffCheckFinding is one breaking-change finding emitted by `devmap diff-check`.
type DiffCheckFinding struct {
	Kind             string            `json:"kind"`
	Path             string            `json:"path"`
	Line             *int              `json:"line,omitempty"`
	Symbol           string            `json:"symbol,omitempty"`
	QualifiedName    string            `json:"qualified_name,omitempty"`
	Route            string            `json:"route,omitempty"`
	Verb             string            `json:"verb,omitempty"`
	BrokenCallers    []DiffCheckCaller `json:"broken_callers,omitempty"`
	MissingInHandler []string          `json:"missing_in_handler,omitempty"`
}

// DiffCheckDegraded is one structured degraded diagnostic emitted by `devmap diff-check`.
type DiffCheckDegraded struct {
	Code   string `json:"code"`
	Path   string `json:"path,omitempty"`
	Reason string `json:"reason"`
}

// DecodeDiffCheck decodes and validates a `devmap diff-check --json` payload,
// failing closed if required completeness fields are missing or any repository
// path is invalid.
func DecodeDiffCheck(raw []byte) (*DiffCheck, error) {
	if len(raw) > maxDiffCheckBytes {
		return nil, fmt.Errorf("devmap diff-check document exceeds %d bytes", maxDiffCheckBytes)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap diff-check did not return a JSON object")
	}
	var w struct {
		Change                *string              `json:"change"`
		BaseSHA               *string              `json:"base_sha"`
		HeadSHA               *string              `json:"head_sha"`
		Complete              *bool                `json:"complete"`
		Cancelled             *bool                `json:"cancelled"`
		FilesTotal            *int                 `json:"files_total"`
		FilesChecked          *int                 `json:"files_checked"`
		FilesSkippedNonSource *int                 `json:"files_skipped_non_source"`
		Findings              *[]DiffCheckFinding  `json:"findings"`
		Degraded              *[]DiffCheckDegraded `json:"degraded"`
	}
	if err := json.Unmarshal(trimmed, &w); err != nil {
		return nil, fmt.Errorf("devmap diff-check returned unparseable output: %w", err)
	}
	var missing []string
	for name, present := range map[string]bool{
		"change": w.Change != nil, "base_sha": w.BaseSHA != nil,
		"head_sha": w.HeadSHA != nil, "complete": w.Complete != nil,
		"findings": w.Findings != nil, "degraded": w.Degraded != nil,
	} {
		if !present {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		sort.Strings(missing)
		return nil, fmt.Errorf("devmap diff-check lacks required field(s) %s; its completeness cannot be qualified", strings.Join(missing, ", "))
	}

	dc := &DiffCheck{
		Change:   *w.Change,
		BaseSHA:  *w.BaseSHA,
		HeadSHA:  *w.HeadSHA,
		Complete: *w.Complete,
		Findings: *w.Findings,
		Degraded: *w.Degraded,
	}
	if w.Cancelled != nil {
		dc.Cancelled = *w.Cancelled
	}
	if w.FilesTotal != nil {
		dc.FilesTotal = *w.FilesTotal
	}
	if w.FilesChecked != nil {
		dc.FilesChecked = *w.FilesChecked
	}
	if w.FilesSkippedNonSource != nil {
		dc.FilesSkippedNonSource = *w.FilesSkippedNonSource
	}

	for i, f := range dc.Findings {
		if f.Kind == "" {
			return nil, fmt.Errorf("devmap diff-check findings[%d] has empty kind", i)
		}
		if f.Path != "" {
			if err := checkRepoPath(f.Path); err != nil {
				return nil, fmt.Errorf("devmap diff-check findings[%d]: %w", i, err)
			}
		}
		for j, c := range f.BrokenCallers {
			if c.CallerFile != "" {
				if err := checkRepoPath(c.CallerFile); err != nil {
					return nil, fmt.Errorf("devmap diff-check findings[%d].broken_callers[%d]: %w", i, j, err)
				}
			}
		}
	}
	for i, d := range dc.Degraded {
		if d.Code == "" {
			return nil, fmt.Errorf("devmap diff-check degraded[%d] has empty code", i)
		}
		if d.Path != "" {
			if err := checkRepoPath(d.Path); err != nil {
				return nil, fmt.Errorf("devmap diff-check degraded[%d]: %w", i, err)
			}
		}
	}
	return dc, nil
}

// DiffCheck runs `devmap diff-check --since <since> --json` against the client's repository.
func (c *Client) DiffCheck(ctx context.Context, since string) (*DiffCheck, error) {
	if since == "" || strings.HasPrefix(since, "-") || strings.ContainsAny(since, "\x00\r\n") {
		return nil, fmt.Errorf("diff-check --since needs a revision, got %q", since)
	}
	out, err := c.invoke(ctx, c.Timeout, nil, "diff-check", "--since="+since)
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		return nil, out.failure("diff-check")
	}
	return DecodeDiffCheck(out.stdout)
}
