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
)

// PreviewMaxSourceBytes matches devmap_extract::MAX_SOURCE_BYTES (1 MiB).
const PreviewMaxSourceBytes = 1 << 20

// PreviewChange constants match devmap-query's PreviewChange enum serialization.
const (
	PreviewChangeAdded            = "Added"
	PreviewChangeRemoved          = "Removed"
	PreviewChangeSignatureChanged = "SignatureChanged"
	PreviewChangeBodyChanged      = "BodyChanged"
	PreviewChangeChanged          = "Changed"
)

// PreviewSymbol is one symbol delta reported by `devmap preview --json`.
type PreviewSymbol struct {
	SymbolName    string `json:"symbol_name"`
	QualifiedName string `json:"qualified_name"`
	Kind          string `json:"kind"`
	Change        string `json:"change"`
	Was           string `json:"was,omitempty"`
	Now           string `json:"now,omitempty"`
}

// PreviewCaller is one call site in another file affected by a removed or
// re-declared symbol in the previewed file.
type PreviewCaller struct {
	TargetSymbol string  `json:"target_symbol"`
	CallerFile   string  `json:"caller_file"`
	CallerSymbol string  `json:"caller_symbol"`
	Confidence   float64 `json:"confidence"`
}

// PreviewCallersPage mirrors devmap-query's budgeted Response<PreviewCaller> envelope.
type PreviewCallersPage struct {
	Items     []PreviewCaller `json:"items"`
	Shown     int             `json:"shown"`
	Hidden    int             `json:"hidden"`
	Total     int             `json:"total"`
	Truncated bool            `json:"truncated"`
}

// PreviewReport is the decoded response from `devmap preview --json` / `devmap_preview`.
type PreviewReport struct {
	FilePath          string             `json:"file_path"`
	ParseStatus       string             `json:"parse_status"`
	DeltaAvailable    bool               `json:"delta_available"`
	FileIsIndexed     bool               `json:"file_is_indexed"`
	ComparedAgainst   string             `json:"compared_against"`
	DegradedReason    string             `json:"degraded_reason,omitempty"`
	Symbols           []PreviewSymbol    `json:"symbols"`
	BodiesNotCompared int                `json:"bodies_not_compared"`
	AmbiguousCallers  int                `json:"ambiguous_callers"`
	BrokenCallers     PreviewCallersPage `json:"broken_callers"`
}

// DecodePreview reads a `devmap preview --json` or `devmap_preview` MCP payload
// and refuses payloads missing required fields so an incomplete or shifted
// producer shape cannot silently decode as "no breaking changes".
func DecodePreview(raw []byte) (*PreviewReport, error) {
	if len(raw) > defaultMaxOutput {
		return nil, fmt.Errorf("devmap preview document exceeds %d bytes", defaultMaxOutput)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap preview did not return a JSON object")
	}
	var w struct {
		FilePath          *string             `json:"file_path"`
		ParseStatus       *string             `json:"parse_status"`
		DeltaAvailable    *bool               `json:"delta_available"`
		FileIsIndexed     *bool               `json:"file_is_indexed"`
		ComparedAgainst   *string             `json:"compared_against"`
		DegradedReason    *string             `json:"degraded_reason"`
		Symbols           *[]PreviewSymbol    `json:"symbols"`
		BodiesNotCompared int                 `json:"bodies_not_compared"`
		AmbiguousCallers  int                 `json:"ambiguous_callers"`
		BrokenCallers     *PreviewCallersPage `json:"broken_callers"`
	}
	if err := json.Unmarshal(trimmed, &w); err != nil {
		return nil, fmt.Errorf("devmap preview returned unparseable output: %w", err)
	}
	var missing []string
	for name, present := range map[string]bool{
		"file_path":        w.FilePath != nil,
		"parse_status":     w.ParseStatus != nil,
		"delta_available":  w.DeltaAvailable != nil,
		"file_is_indexed":  w.FileIsIndexed != nil,
		"compared_against": w.ComparedAgainst != nil,
		"symbols":          w.Symbols != nil,
		"broken_callers":   w.BrokenCallers != nil,
	} {
		if !present {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		sort.Strings(missing)
		return nil, fmt.Errorf("devmap preview lacks required field(s) %s", strings.Join(missing, ", "))
	}
	if err := checkRepoPath(*w.FilePath); err != nil {
		return nil, fmt.Errorf("devmap preview file_path: %w", err)
	}
	for i, c := range w.BrokenCallers.Items {
		if err := checkRepoPath(c.CallerFile); err != nil {
			return nil, fmt.Errorf("devmap preview broken_callers[%d]: %w", i, err)
		}
	}
	var degradedReason string
	if w.DegradedReason != nil {
		degradedReason = *w.DegradedReason
	}
	callers := *w.BrokenCallers
	if callers.Items == nil {
		callers.Items = []PreviewCaller{}
	}
	symbols := *w.Symbols
	if symbols == nil {
		symbols = []PreviewSymbol{}
	}
	return &PreviewReport{
		FilePath:          *w.FilePath,
		ParseStatus:       *w.ParseStatus,
		DeltaAvailable:    *w.DeltaAvailable,
		FileIsIndexed:     *w.FileIsIndexed,
		ComparedAgainst:   *w.ComparedAgainst,
		DegradedReason:    degradedReason,
		Symbols:           symbols,
		BodiesNotCompared: w.BodiesNotCompared,
		AmbiguousCallers:  w.AmbiguousCallers,
		BrokenCallers:     callers,
	}, nil
}

// Preview runs `devmap preview` (or `devmap_preview` over a warm MCP session)
// for a repository-relative path and candidate buffer without mutating the
// index.
func (c *Client) Preview(ctx context.Context, filePath string, content []byte) (*PreviewReport, error) {
	if err := checkRepoPath(filePath); err != nil {
		return nil, fmt.Errorf("preview --file needs a repository path: %w", err)
	}
	if strings.HasPrefix(filePath, "-") || strings.ContainsAny(filePath, "\x00\r\n") {
		return nil, fmt.Errorf("preview --file rejected unsafe path %q", filePath)
	}
	if len(filePath) > mcpMaxTargetBytes {
		return nil, fmt.Errorf("devmap preview path exceeds %d bytes", mcpMaxTargetBytes)
	}
	if content == nil {
		content = []byte{}
	}
	if len(content) > PreviewMaxSourceBytes {
		return nil, fmt.Errorf("devmap preview source exceeds %d bytes", PreviewMaxSourceBytes)
	}

	budget := c.Budget
	if budget <= 0 {
		budget = 2000
	}
	if budget > mcpMaxBudget {
		budget = mcpMaxBudget
	}

	// Prefer the warm MCP session when enabled so multi-file previews reuse one
	// process instead of spawning a subprocess per file.
	var warmRaw json.RawMessage
	if handled, err := c.decodeWarmMCPTool(ctx, &warmRaw, c.Timeout, "preview", "devmap_preview", map[string]any{
		"repo_path": c.Root,
		"file":      filePath,
		"content":   string(content),
		"budget":    budget,
	}); handled {
		if err != nil {
			return nil, err
		}
		return DecodePreview(warmRaw)
	}

	out, err := c.invoke(ctx, c.Timeout, content,
		"preview",
		"--file="+filePath,
		"--content=-",
		"--budget", strconv.Itoa(budget),
	)
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		return nil, out.failure("preview")
	}
	return DecodePreview(out.stdout)
}
