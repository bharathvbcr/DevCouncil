package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strconv"
	"strings"
	"time"
)

// maxSlicePRBytes bounds a slice-pr JSON document read from a subprocess or
// caller-provided byte slice.
const maxSlicePRBytes = defaultMaxOutput

const (
	defaultSlicePRBudget = 8000
	maxSlicePRBudget     = 100_000
	maxSlicePRDepth      = 64
	maxSlicePRHunks      = 4096
)

// SlicePROptions configures a `devmap slice-pr` invocation.
type SlicePROptions struct {
	// Since is the base revision to diff against the indexed head commit.
	Since string
	// ExpectedHeadSHA, when non-empty, must match the slice's HeadSHA (and
	// Change range post-image SHA) or SlicePR fails closed.
	ExpectedHeadSHA string
	// Budget caps tokens_used. Zero uses the client's Budget (or 8000 if unset).
	Budget int
	// Depth bounds inbound caller / outbound callee traversal (0 uses CLI default).
	Depth int
	// MaxHunks bounds diff hunks considered for packing (0 uses CLI default).
	MaxHunks int
}

// SliceHunk is one packed unified diff hunk.
type SliceHunk struct {
	FilePath     string `json:"file_path"`
	OldStart     int    `json:"old_start"`
	OldLines     int    `json:"old_lines"`
	NewStart     int    `json:"new_start"`
	NewLines     int    `json:"new_lines"`
	DeletionOnly bool   `json:"deletion_only"`
	Header       string `json:"header"`
	Patch        string `json:"patch"`
	Tokens       int    `json:"tokens"`
}

// SliceSymbol is one packed changed (seed) symbol body.
type SliceSymbol struct {
	QualifiedName string `json:"qualified_name"`
	FilePath      string `json:"file_path"`
	StartLine     int    `json:"start_line"`
	EndLine       int    `json:"end_line"`
	ChangedLines  int    `json:"changed_lines"`
	DeletionOnly  bool   `json:"deletion_only"`
	Body          string `json:"body"`
	Tokens        int    `json:"tokens"`
}

// SliceContextSymbol is one packed distance-ranked caller or callee symbol.
type SliceContextSymbol struct {
	QualifiedName string `json:"qualified_name"`
	FilePath      string `json:"file_path"`
	Distance      int    `json:"distance"`
	StartLine     int    `json:"start_line"`
	EndLine       int    `json:"end_line"`
	Body          string `json:"body"`
	Tokens        int    `json:"tokens"`
}

// SlicePRResult is the decoded, validated output of `devmap slice-pr --json`,
// paired with the atomic snapshot Status observed before and after execution.
type SlicePRResult struct {
	Change       string               `json:"change"`
	HeadSHA      string               `json:"head_sha"`
	Budget       int                  `json:"budget"`
	Depth        int                  `json:"depth"`
	MaxHunks     int                  `json:"max_hunks"`
	Resolution   string               `json:"resolution"`
	Shown        int                  `json:"shown"`
	Total        int                  `json:"total"`
	Hidden       int                  `json:"hidden"`
	Truncated    bool                 `json:"truncated"`
	TokensUsed   int                  `json:"tokens_used"`
	Complete     bool                 `json:"complete"`
	Hunks        []SliceHunk          `json:"hunks"`
	Symbols      []SliceSymbol        `json:"symbols"`
	Callers      []SliceContextSymbol `json:"callers"`
	Callees      []SliceContextSymbol `json:"callees"`
	Unattributed []BlastUnattributed  `json:"unattributed"`
	Unavailable  []BlastUnavailable   `json:"unavailable"`
	Index        *Status              `json:"index,omitempty"`
}

// Head returns the 40-hex commit SHA suffix from Change (`<since>..<head>`), or
// empty string if Change does not carry one.
func (s *SlicePRResult) Head() string {
	at := strings.LastIndex(s.Change, "..")
	if at < 0 {
		return ""
	}
	if head := s.Change[at+2:]; isFullSHA40(head) {
		return head
	}
	return ""
}

// DecodeSlicePR decodes and strictly validates a `devmap slice-pr --json`
// document, refusing missing completeness fields, impossible counts, budget
// overflows, invalid repository paths, and oversized payloads.
func DecodeSlicePR(raw []byte) (*SlicePRResult, error) {
	if len(raw) > maxSlicePRBytes {
		return nil, fmt.Errorf("devmap slice-pr document exceeds %d bytes", maxSlicePRBytes)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap slice-pr did not return a JSON object")
	}

	var w struct {
		Change       *string               `json:"change"`
		HeadSHA      *string               `json:"head_sha"`
		Budget       *int                  `json:"budget"`
		Depth        *int                  `json:"depth"`
		MaxHunks     *int                  `json:"max_hunks"`
		Resolution   *string               `json:"resolution"`
		Shown        *int                  `json:"shown"`
		Total        *int                  `json:"total"`
		Hidden       *int                  `json:"hidden"`
		Truncated    *bool                 `json:"truncated"`
		TokensUsed   *int                  `json:"tokens_used"`
		Complete     *bool                 `json:"complete"`
		Hunks        *[]SliceHunk          `json:"hunks"`
		Symbols      *[]SliceSymbol        `json:"symbols"`
		Callers      *[]SliceContextSymbol `json:"callers"`
		Callees      *[]SliceContextSymbol `json:"callees"`
		Unattributed *[]struct {
			Path   string `json:"path"`
			Reason *struct {
				Kind          string `json:"kind"`
				NearestSymbol string `json:"nearest_symbol"`
				NonSymbolKind string `json:"non_symbol_kind"`
			} `json:"reason"`
		} `json:"unattributed"`
		Unavailable *[]json.RawMessage `json:"unavailable"`
	}
	if err := json.Unmarshal(trimmed, &w); err != nil {
		return nil, fmt.Errorf("devmap slice-pr returned unparseable output: %w", err)
	}

	var missing []string
	for name, present := range map[string]bool{
		"change":       w.Change != nil,
		"head_sha":     w.HeadSHA != nil,
		"budget":       w.Budget != nil,
		"resolution":   w.Resolution != nil && strings.TrimSpace(*w.Resolution) != "",
		"shown":        w.Shown != nil,
		"total":        w.Total != nil,
		"hidden":       w.Hidden != nil,
		"truncated":    w.Truncated != nil,
		"tokens_used":  w.TokensUsed != nil,
		"complete":     w.Complete != nil,
		"hunks":        w.Hunks != nil,
		"symbols":      w.Symbols != nil,
		"callers":      w.Callers != nil,
		"callees":      w.Callees != nil,
		"unattributed": w.Unattributed != nil,
		"unavailable":  w.Unavailable != nil,
	} {
		if !present {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		sort.Strings(missing)
		return nil, fmt.Errorf("devmap slice-pr lacks required completeness field(s) %s", strings.Join(missing, ", "))
	}

	if !isFullSHA40(*w.HeadSHA) {
		return nil, fmt.Errorf("devmap slice-pr head_sha %q is not a 40-character hex commit SHA", *w.HeadSHA)
	}
	if *w.Budget < 1 {
		return nil, fmt.Errorf("devmap slice-pr budget must be positive, got %d", *w.Budget)
	}
	carried := len(*w.Hunks) + len(*w.Symbols) + len(*w.Callers) + len(*w.Callees)
	if *w.Shown < 0 || *w.Total < 0 || *w.Hidden < 0 || *w.Shown > *w.Total ||
		*w.Shown != carried || *w.Hidden != *w.Total-*w.Shown || *w.Truncated != (*w.Hidden > 0) {
		return nil, fmt.Errorf("devmap slice-pr carries impossible completeness counts (shown=%d hidden=%d total=%d truncated=%t carried=%d)",
			*w.Shown, *w.Hidden, *w.Total, *w.Truncated, carried)
	}
	if *w.TokensUsed < 0 || *w.TokensUsed > *w.Budget {
		return nil, fmt.Errorf("devmap slice-pr tokens_used (%d) violates budget (%d)", *w.TokensUsed, *w.Budget)
	}

	res := &SlicePRResult{
		Change:     *w.Change,
		HeadSHA:    *w.HeadSHA,
		Budget:     *w.Budget,
		Resolution: *w.Resolution,
		Shown:      *w.Shown,
		Total:      *w.Total,
		Hidden:     *w.Hidden,
		Truncated:  *w.Truncated,
		TokensUsed: *w.TokensUsed,
		Complete:   *w.Complete,
		Hunks:      *w.Hunks,
		Symbols:    *w.Symbols,
		Callers:    *w.Callers,
		Callees:    *w.Callees,
	}
	if w.Depth != nil {
		res.Depth = *w.Depth
	}
	if w.MaxHunks != nil {
		res.MaxHunks = *w.MaxHunks
	}

	if changeHead := res.Head(); changeHead != "" && changeHead != res.HeadSHA {
		return nil, fmt.Errorf("devmap slice-pr change head %q disagrees with head_sha %q", changeHead, res.HeadSHA)
	}

	for i, h := range res.Hunks {
		if err := checkRepoPath(h.FilePath); err != nil {
			return nil, fmt.Errorf("devmap slice-pr hunks[%d]: %w", i, err)
		}
	}
	for i, s := range res.Symbols {
		if err := checkRepoPath(s.FilePath); err != nil || s.QualifiedName == "" {
			return nil, fmt.Errorf("devmap slice-pr symbols[%d] is not an identified symbol", i)
		}
	}
	for i, c := range res.Callers {
		if err := checkRepoPath(c.FilePath); err != nil || c.QualifiedName == "" || c.Distance < 0 {
			return nil, fmt.Errorf("devmap slice-pr callers[%d] is not an identified symbol", i)
		}
	}
	for i, c := range res.Callees {
		if err := checkRepoPath(c.FilePath); err != nil || c.QualifiedName == "" || c.Distance < 0 {
			return nil, fmt.Errorf("devmap slice-pr callees[%d] is not an identified symbol", i)
		}
	}
	for i, u := range *w.Unattributed {
		if err := checkRepoPath(u.Path); err != nil {
			return nil, fmt.Errorf("devmap slice-pr unattributed[%d]: %w", i, err)
		}
		if u.Reason == nil || u.Reason.Kind == "" {
			return nil, fmt.Errorf("devmap slice-pr unattributed[%d] (%s) has no reason kind", i, u.Path)
		}
		res.Unattributed = append(res.Unattributed, BlastUnattributed{
			Path:          u.Path,
			Reason:        u.Reason.Kind,
			NearestSymbol: u.Reason.NearestSymbol,
			NonSymbolKind: u.Reason.NonSymbolKind,
		})
	}
	for i, entry := range *w.Unavailable {
		var u struct {
			Kind    string  `json:"kind"`
			Depth   *int    `json:"depth"`
			Reached *int    `json:"reached"`
			Lines   *uint64 `json:"lines"`
			Ranges  *int    `json:"ranges"`
		}
		if err := json.Unmarshal(entry, &u); err != nil || u.Kind == "" {
			return nil, fmt.Errorf("devmap slice-pr unavailable[%d] carries no kind: %s", i, entry)
		}
		res.Unavailable = append(res.Unavailable, BlastUnavailable{
			Kind: u.Kind, Depth: u.Depth, Reached: u.Reached, Lines: u.Lines, Ranges: u.Ranges, Raw: entry,
		})
	}
	return res, nil
}

// SlicePR executes `devmap slice-pr` with host contract v1 capability validation,
// atomic snapshot identity checks (`DBPath` and `GenerationID` before and after
// execution), strict completeness envelope decoding, and `HeadSHA` parity checks.
func (c *Client) SlicePR(ctx context.Context, opts SlicePROptions) (*SlicePRResult, error) {
	if opts.Since == "" || strings.HasPrefix(opts.Since, "-") || strings.ContainsAny(opts.Since, "\x00\r\n") {
		return nil, fmt.Errorf("slice-pr --since needs a revision, got %q", opts.Since)
	}
	if opts.ExpectedHeadSHA != "" && !isFullSHA40(opts.ExpectedHeadSHA) {
		return nil, fmt.Errorf("slice-pr expected head SHA %q is not a 40-character hex commit SHA", opts.ExpectedHeadSHA)
	}
	budget := opts.Budget
	if budget == 0 {
		if c.Budget > 0 {
			budget = c.Budget
		} else {
			budget = defaultSlicePRBudget
		}
	}
	if budget < 1 || budget > maxSlicePRBudget {
		return nil, fmt.Errorf("slice-pr budget must be in 1..%d, got %d", maxSlicePRBudget, budget)
	}
	if opts.Depth < 0 || opts.Depth > maxSlicePRDepth {
		return nil, fmt.Errorf("slice-pr depth must be in 0..%d, got %d", maxSlicePRDepth, opts.Depth)
	}
	if opts.MaxHunks < 0 || opts.MaxHunks > maxSlicePRHunks {
		return nil, fmt.Errorf("slice-pr max_hunks must be in 0..%d, got %d", maxSlicePRHunks, opts.MaxHunks)
	}

	timeout := c.Timeout
	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	statusCtx := withCLIStatus(ctx)
	before, _, err := c.readStatus(statusCtx)
	if err != nil {
		return nil, fmt.Errorf("check slice_pr readiness: %w", err)
	}
	if err := validateAdvancedStatus(before, QuerySlicePR); err != nil {
		return nil, err
	}

	args := []string{
		"slice-pr",
		"--since=" + opts.Since,
		"--budget", strconv.Itoa(budget),
	}
	if opts.Depth > 0 {
		args = append(args, "--depth", strconv.Itoa(opts.Depth))
	}
	if opts.MaxHunks > 0 {
		args = append(args, "--max-hunks", strconv.Itoa(opts.MaxHunks))
	}

	out, err := c.invoke(ctx, timeout, nil, args...)
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		return nil, out.failure("slice-pr")
	}

	res, err := DecodeSlicePR(out.stdout)
	if err != nil {
		return nil, err
	}
	if res.TokensUsed > budget {
		return nil, fmt.Errorf("devmap slice-pr tokens_used (%d) exceeds requested budget (%d)", res.TokensUsed, budget)
	}
	if opts.ExpectedHeadSHA != "" && res.HeadSHA != opts.ExpectedHeadSHA {
		return nil, fmt.Errorf("devmap slice-pr head_sha mismatch: got %s, expected %s", res.HeadSHA, opts.ExpectedHeadSHA)
	}

	after, _, err := c.readStatus(statusCtx)
	if err != nil {
		return nil, fmt.Errorf("qualify slice_pr result with index status: %w", err)
	}
	if err := validateAdvancedStatus(after, QuerySlicePR); err != nil {
		return nil, err
	}
	if after.DBPath != before.DBPath || after.GenerationID != before.GenerationID {
		return nil, fmt.Errorf("devmap index changed during slice_pr (before db=%q generation=%d; after db=%q generation=%d); the answer cannot be qualified atomically",
			before.DBPath, before.GenerationID, after.DBPath, after.GenerationID)
	}

	res.Index = after
	return res, nil
}
