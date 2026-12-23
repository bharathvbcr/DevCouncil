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

// PRGateBundleSchemaVersion is the versioned schema identifier for
// `devmap prgate-bundle --json`.
const PRGateBundleSchemaVersion = "dc.prgate_bundle/v1"

// maxPRGateBundleBytes bounds a prgate-bundle document read from disk or a pipe.
const maxPRGateBundleBytes = defaultMaxOutput

// defaultPRGateBundleWireJSONBytes is the --max-json-bytes wire budget passed to
// `devmap prgate-bundle` so valid multi-stage bundles are not trimmed at the
// 256 KiB single-query default while remaining strictly memory-bounded.
const defaultPRGateBundleWireJSONBytes = 16 << 20

// ErrPRGateBundleUnsupported is returned by Client.PRGateBundle when the
// invoked devmap binary does not recognize the `prgate-bundle` subcommand,
// signaling callers to fall back to the legacy multi-command stage loop.
var ErrPRGateBundleUnsupported = errors.New("devmap binary does not support prgate-bundle")

// PRGateBundleOptions configures one `devmap prgate-bundle` invocation.
type PRGateBundleOptions struct {
	Since               string
	Head                string
	Depth               int
	DiagnosticPaths     []string
	ChangedFiles        []string
	DiagnosticsBudget   int
	NoChurn             bool
	ShapeFilter         string
	AccessProvenance    bool
	AccessMaxSeeds      int
	AccessTimeout       time.Duration
	PreviewTimeout      time.Duration
	PreviewMaxFileBytes int64
}

// PRGateBundlePreview is one per-file preview entry inside a PRGateBundle.
type PRGateBundlePreview struct {
	Path    string
	Report  *PreviewReport
	Err     error
	Skipped bool
}

// PRGateBundleAccessSummary is the batched advisory access-provenance summary
// emitted inside a PRGateBundle.
type PRGateBundleAccessSummary struct {
	Probed          bool `json:"probed"`
	Available       bool `json:"available"`
	SeedsChecked    int  `json:"seeds_checked"`
	SeedsOmitted    int  `json:"seeds_omitted"`
	MutatingSeeds   int  `json:"mutating_seeds"`
	ReadOnlySeeds   int  `json:"readonly_seeds"`
	UnrecordedSites int  `json:"unrecorded_sites"`
	TruncatedWalks  int  `json:"truncated_walks"`
}

// PRGateBundle is the decoded output of `devmap prgate-bundle --json`.
// Each stage carries its typed payload and isolated stage error.
type PRGateBundle struct {
	Schema       string
	GenerationID *int64
	IndexedHead  string

	Blast    *Blast
	BlastErr error

	DiffCheck    *DiffCheck
	DiffCheckErr error

	BreakingCheck    *BreakingCheckReport
	BreakingCheckErr error

	Diagnostics    *Diagnostics
	DiagnosticsErr error

	Previews    []PRGateBundlePreview
	PreviewsErr error

	ShapeCheck    *ShapeCheckReport
	ShapeCheckErr error

	AccessProvenance    *PRGateBundleAccessSummary
	AccessProvenanceErr error
}

func isNullJSON(raw json.RawMessage) bool {
	trimmed := bytes.TrimSpace(raw)
	return len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null"))
}

// DecodePRGateBundle strictly validates and decodes a `dc.prgate_bundle/v1`
// JSON document, delegating each non-null stage payload to its strict stage
// decoder while preserving isolated per-stage errors.
func DecodePRGateBundle(raw []byte) (*PRGateBundle, error) {
	if len(raw) > maxPRGateBundleBytes {
		return nil, fmt.Errorf("devmap prgate-bundle document exceeds %d bytes", maxPRGateBundleBytes)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap prgate-bundle did not return a JSON object")
	}

	var w struct {
		Schema                *string         `json:"schema"`
		GenerationID          *int64          `json:"generation_id"`
		IndexedHead           *string         `json:"indexed_head"`
		Blast                 json.RawMessage `json:"blast"`
		BlastError            *string         `json:"blast_error"`
		DiffCheck             json.RawMessage `json:"diff_check"`
		DiffCheckError        *string         `json:"diff_check_error"`
		BreakingCheck         json.RawMessage `json:"breaking_check"`
		BreakingCheckError    *string         `json:"breaking_check_error"`
		Diagnostics           json.RawMessage `json:"diagnostics"`
		DiagnosticsError      *string         `json:"diagnostics_error"`
		Previews              json.RawMessage `json:"previews"`
		PreviewsError         *string         `json:"previews_error"`
		ShapeCheck            json.RawMessage `json:"shape_check"`
		ShapeCheckError       *string         `json:"shape_check_error"`
		AccessProvenance      json.RawMessage `json:"access_provenance"`
		AccessProvenanceError *string         `json:"access_provenance_error"`
		Truncated             json.RawMessage `json:"truncated"`
		ResultTruncation      json.RawMessage `json:"result_truncation"`
	}
	if err := json.Unmarshal(trimmed, &w); err != nil {
		return nil, fmt.Errorf("decode devmap prgate-bundle: %w", err)
	}
	if w.Schema == nil || *w.Schema != PRGateBundleSchemaVersion {
		got := ""
		if w.Schema != nil {
			got = *w.Schema
		}
		return nil, fmt.Errorf("unexpected prgate-bundle schema %q (want %q)", got, PRGateBundleSchemaVersion)
	}

	// The cut is made on the whole document, so it can fall in any stage's list
	// of findings, and the stage reads as clean without them. No stage of a cut
	// bundle is trusted.
	if tr, err := decodeBlastTruncation(w.Truncated, w.ResultTruncation); err != nil {
		return nil, fmt.Errorf("prgate-bundle: %w", err)
	} else if tr != nil {
		return nil, fmt.Errorf("devmap cut the prgate-bundle answer from %d bytes to fit a %d-byte budget; its stages cannot be read as complete", tr.OriginalBytes, tr.BudgetBytes)
	}

	bundle := &PRGateBundle{
		Schema:       *w.Schema,
		GenerationID: w.GenerationID,
	}
	if w.IndexedHead != nil {
		bundle.IndexedHead = *w.IndexedHead
	}

	// Stage 1: blast
	if w.BlastError != nil && *w.BlastError != "" {
		bundle.BlastErr = errors.New(*w.BlastError)
	} else if !isNullJSON(w.Blast) {
		b, err := DecodeBlast(w.Blast)
		if err != nil {
			return nil, fmt.Errorf("prgate-bundle blast: %w", err)
		}
		bundle.Blast = b
	}

	// Stage 2: diff-check
	if w.DiffCheckError != nil && *w.DiffCheckError != "" {
		bundle.DiffCheckErr = errors.New(*w.DiffCheckError)
	} else if !isNullJSON(w.DiffCheck) {
		dc, err := DecodeDiffCheck(w.DiffCheck)
		if err != nil {
			return nil, fmt.Errorf("prgate-bundle diff_check: %w", err)
		}
		bundle.DiffCheck = dc
	}

	// Stage 3: breaking-check
	if w.BreakingCheckError != nil && *w.BreakingCheckError != "" {
		bundle.BreakingCheckErr = errors.New(*w.BreakingCheckError)
	} else if !isNullJSON(w.BreakingCheck) {
		bc, err := DecodeBreakingCheck(w.BreakingCheck)
		if err != nil {
			return nil, fmt.Errorf("prgate-bundle breaking_check: %w", err)
		}
		bundle.BreakingCheck = bc
	}

	// Stage 4: diagnostics
	if w.DiagnosticsError != nil && *w.DiagnosticsError != "" {
		bundle.DiagnosticsErr = errors.New(*w.DiagnosticsError)
	} else if !isNullJSON(w.Diagnostics) {
		var diag Diagnostics
		if err := json.Unmarshal(w.Diagnostics, &diag); err != nil {
			return nil, fmt.Errorf("prgate-bundle diagnostics: %w", err)
		}
		if diag.SchemaVersion != 1 {
			return nil, fmt.Errorf("prgate-bundle diagnostics returned unsupported schema_version %d (expected 1)", diag.SchemaVersion)
		}
		bundle.Diagnostics = &diag
	}

	// Stage 5: previews
	if w.PreviewsError != nil && *w.PreviewsError != "" {
		bundle.PreviewsErr = errors.New(*w.PreviewsError)
	} else if !isNullJSON(w.Previews) {
		var rawItems []struct {
			Path    *string         `json:"path"`
			Report  json.RawMessage `json:"report"`
			Error   *string         `json:"error"`
			Skipped bool            `json:"skipped"`
		}
		if err := json.Unmarshal(w.Previews, &rawItems); err != nil {
			return nil, fmt.Errorf("prgate-bundle previews: %w", err)
		}
		items := make([]PRGateBundlePreview, 0, len(rawItems))
		for i, item := range rawItems {
			if item.Path == nil || *item.Path == "" {
				return nil, fmt.Errorf("prgate-bundle previews[%d] missing path", i)
			}
			if err := checkRepoPath(*item.Path); err != nil {
				return nil, fmt.Errorf("prgate-bundle previews[%d] path: %w", i, err)
			}
			entry := PRGateBundlePreview{
				Path:    *item.Path,
				Skipped: item.Skipped,
			}
			if item.Error != nil && *item.Error != "" {
				entry.Err = errors.New(*item.Error)
			} else if !isNullJSON(item.Report) {
				rep, err := DecodePreview(item.Report)
				if err != nil {
					return nil, fmt.Errorf("prgate-bundle previews[%d] report: %w", i, err)
				}
				entry.Report = rep
			}
			items = append(items, entry)
		}
		bundle.Previews = items
	}

	// Stage 6: shape-check
	if w.ShapeCheckError != nil && *w.ShapeCheckError != "" {
		bundle.ShapeCheckErr = errors.New(*w.ShapeCheckError)
	} else if !isNullJSON(w.ShapeCheck) {
		sc, err := DecodeShapeCheck(w.ShapeCheck)
		if err != nil {
			return nil, fmt.Errorf("prgate-bundle shape_check: %w", err)
		}
		bundle.ShapeCheck = sc
	}

	// Stage 7: access provenance
	if w.AccessProvenanceError != nil && *w.AccessProvenanceError != "" {
		bundle.AccessProvenanceErr = errors.New(*w.AccessProvenanceError)
	} else if !isNullJSON(w.AccessProvenance) {
		acc, err := decodePRGateBundleAccess(w.AccessProvenance)
		if err != nil {
			return nil, fmt.Errorf("prgate-bundle access_provenance: %w", err)
		}
		bundle.AccessProvenance = acc
	}

	return bundle, nil
}

func decodePRGateBundleAccess(raw []byte) (*PRGateBundleAccessSummary, error) {
	var w struct {
		Probed          *bool `json:"probed"`
		Available       *bool `json:"available"`
		SeedsChecked    *int  `json:"seeds_checked"`
		SeedsOmitted    *int  `json:"seeds_omitted"`
		MutatingSeeds   *int  `json:"mutating_seeds"`
		ReadOnlySeeds   *int  `json:"readonly_seeds"`
		UnrecordedSites *int  `json:"unrecorded_sites"`
		TruncatedWalks  *int  `json:"truncated_walks"`
	}
	if err := json.Unmarshal(raw, &w); err != nil {
		return nil, err
	}
	var missing []string
	for name, present := range map[string]bool{
		"probed":           w.Probed != nil,
		"available":        w.Available != nil,
		"seeds_checked":    w.SeedsChecked != nil,
		"seeds_omitted":    w.SeedsOmitted != nil,
		"mutating_seeds":   w.MutatingSeeds != nil,
		"readonly_seeds":   w.ReadOnlySeeds != nil,
		"unrecorded_sites": w.UnrecordedSites != nil,
		"truncated_walks":  w.TruncatedWalks != nil,
	} {
		if !present {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		sort.Strings(missing)
		return nil, fmt.Errorf("missing required field(s) %s", strings.Join(missing, ", "))
	}
	for name, val := range map[string]int{
		"seeds_checked":    *w.SeedsChecked,
		"seeds_omitted":    *w.SeedsOmitted,
		"mutating_seeds":   *w.MutatingSeeds,
		"readonly_seeds":   *w.ReadOnlySeeds,
		"unrecorded_sites": *w.UnrecordedSites,
		"truncated_walks":  *w.TruncatedWalks,
	} {
		if val < 0 {
			return nil, fmt.Errorf("%s must be non-negative, got %d", name, val)
		}
	}
	return &PRGateBundleAccessSummary{
		Probed:          *w.Probed,
		Available:       *w.Available,
		SeedsChecked:    *w.SeedsChecked,
		SeedsOmitted:    *w.SeedsOmitted,
		MutatingSeeds:   *w.MutatingSeeds,
		ReadOnlySeeds:   *w.ReadOnlySeeds,
		UnrecordedSites: *w.UnrecordedSites,
		TruncatedWalks:  *w.TruncatedWalks,
	}, nil
}

func isPRGateBundleUnsupported(out invocation) bool {
	if out.runErr == nil {
		return false
	}
	combined := strings.ToLower(strings.TrimSpace(string(out.stderr.text)) + "\n" + strings.TrimSpace(string(out.stdout)))
	if strings.TrimSpace(combined) == "" {
		// Legacy stub scripts that exit non-zero silently on unknown subcommands.
		return true
	}
	for _, needle := range []string{
		"unrecognized subcommand",
		"unknown subcommand",
		"unknown command",
		"unexpected devmap args",
	} {
		if strings.Contains(combined, needle) {
			return true
		}
	}
	return false
}

// PRGateBundle runs `devmap prgate-bundle --json` to execute all seven PR gate
// analysis stages in one devmap process against one open SQLite store and
// pinned generation.
//
// If the devmap binary does not recognize `prgate-bundle`, PRGateBundle returns
// ErrPRGateBundleUnsupported so callers can fall back to the legacy stage loop.
func (c *Client) PRGateBundle(ctx context.Context, opts PRGateBundleOptions) (*PRGateBundle, error) {
	if opts.Since == "" || strings.HasPrefix(opts.Since, "-") || strings.ContainsAny(opts.Since, "\x00\r\n") {
		return nil, fmt.Errorf("prgate-bundle --since needs a revision, got %q", opts.Since)
	}
	if opts.Head != "" && (strings.HasPrefix(opts.Head, "-") || strings.ContainsAny(opts.Head, "\x00\r\n")) {
		return nil, fmt.Errorf("prgate-bundle --head rejected unsafe value %q", opts.Head)
	}
	if opts.ShapeFilter != "" && (strings.HasPrefix(opts.ShapeFilter, "-") || strings.ContainsAny(opts.ShapeFilter, "\x00\r\n")) {
		return nil, fmt.Errorf("prgate-bundle --shape-filter rejected unsafe value %q", opts.ShapeFilter)
	}

	wireBudget := defaultPRGateBundleWireJSONBytes
	if c.maxOutput > 0 && c.maxOutput < wireBudget {
		wireBudget = c.maxOutput
	}

	args := []string{
		"--max-json-bytes=" + strconv.Itoa(wireBudget),
		"prgate-bundle",
		"--since=" + opts.Since,
	}
	if opts.Head != "" {
		args = append(args, "--head="+opts.Head)
	}
	if opts.Depth > 0 {
		args = append(args, "--depth="+strconv.Itoa(opts.Depth))
	}

	diagBudget := opts.DiagnosticsBudget
	if diagBudget <= 0 {
		diagBudget = c.Budget
	}
	if diagBudget <= 0 {
		diagBudget = 4000
	}
	args = append(args, "--diagnostics-budget="+strconv.Itoa(diagBudget))

	for _, p := range opts.DiagnosticPaths {
		if strings.TrimSpace(p) != "" {
			args = append(args, "--path="+p)
		}
	}
	for _, p := range opts.ChangedFiles {
		if strings.TrimSpace(p) != "" {
			args = append(args, "--changed-file="+p)
		}
	}
	if opts.NoChurn {
		args = append(args, "--no-churn")
	}
	if opts.ShapeFilter != "" {
		args = append(args, "--shape-filter="+opts.ShapeFilter)
	}
	if opts.AccessProvenance {
		args = append(args, "--access-provenance")
		if opts.AccessMaxSeeds > 0 {
			args = append(args, "--access-max-seeds="+strconv.Itoa(opts.AccessMaxSeeds))
		}
		if opts.AccessTimeout > 0 {
			args = append(args, "--access-timeout-ms="+strconv.FormatInt(opts.AccessTimeout.Milliseconds(), 10))
		}
	}
	if opts.PreviewTimeout > 0 {
		args = append(args, "--preview-timeout-ms="+strconv.FormatInt(opts.PreviewTimeout.Milliseconds(), 10))
	}
	if opts.PreviewMaxFileBytes > 0 {
		args = append(args, "--preview-max-file-bytes="+strconv.FormatInt(opts.PreviewMaxFileBytes, 10))
	}

	out, err := c.invoke(ctx, c.Timeout, nil, args...)
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		if isPRGateBundleUnsupported(out) {
			return nil, ErrPRGateBundleUnsupported
		}
		return nil, out.failure("prgate-bundle")
	}
	return DecodePRGateBundle(out.stdout)
}
