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
	SpanStart     int    `json:"span_start,omitempty"`
	SpanEnd       int    `json:"span_end,omitempty"`
}

// PreviewCaller is one caller edge affected by a removed or re-declared symbol.
type PreviewCaller struct {
	TargetSymbol string  `json:"target_symbol"`
	CallerFile   string  `json:"caller_file"`
	CallerSymbol string  `json:"caller_symbol"`
	Confidence   float64 `json:"confidence"`
}

// PreviewCallersPage mirrors devmap-query's Response<PreviewCaller> envelope.
type PreviewCallersPage struct {
	Items     []PreviewCaller `json:"items"`
	Shown     int             `json:"shown"`
	Hidden    int             `json:"hidden"`
	Total     int             `json:"total"`
	Truncated bool            `json:"truncated"`
}

// PreviewReport is the decoded JSON output of `devmap preview --file=<path> --content=- --json`.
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

// DecodePreview reads a `devmap preview --json` document and refuses payloads
// missing required fields so an incomplete or shifted producer shape cannot
// silently decode as "no breaking changes".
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
	return &PreviewReport{
		FilePath:          *w.FilePath,
		ParseStatus:       *w.ParseStatus,
		DeltaAvailable:    *w.DeltaAvailable,
		FileIsIndexed:     *w.FileIsIndexed,
		ComparedAgainst:   *w.ComparedAgainst,
		DegradedReason:    degradedReason,
		Symbols:           *w.Symbols,
		BodiesNotCompared: w.BodiesNotCompared,
		AmbiguousCallers:  w.AmbiguousCallers,
		BrokenCallers:     callers,
	}, nil
}

// Preview runs `devmap --json preview --file=<file> --content=-` with content on stdin.
func (c *Client) Preview(ctx context.Context, file string, content []byte) (*PreviewReport, error) {
	if err := checkRepoPath(file); err != nil {
		return nil, fmt.Errorf("preview --file needs a repository path: %w", err)
	}
	if strings.HasPrefix(file, "-") || strings.ContainsAny(file, "\x00\r\n") {
		return nil, fmt.Errorf("preview --file rejected unsafe path %q", file)
	}
	if content == nil {
		content = []byte{}
	}
	var raw json.RawMessage
	if _, err := c.decodeWithStdin(ctx, &raw, c.Timeout, content, "preview", "--file="+file, "--content=-"); err != nil {
		return nil, err
	}
	return DecodePreview(raw)
}
