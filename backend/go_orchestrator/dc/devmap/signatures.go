package devmap

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
)

// SymbolSignatureRow holds the stateless comment-immune AST hashes extracted
// for one symbol by `devmap --json signatures`.
type SymbolSignatureRow struct {
	Name            string `json:"name"`
	QualifiedName   string `json:"qualified_name"`
	Kind            string `json:"kind"`
	DeclarationHash string `json:"declaration_hash,omitempty"`
	BodyExact       string `json:"body_exact,omitempty"`
	BodyNodes       uint32 `json:"body_nodes,omitempty"`
}

// FileSignatures holds the stateless AST signature extraction for one file.
type FileSignatures struct {
	Path         string               `json:"path"`
	Language     string               `json:"language"`
	ParseOutcome string               `json:"parse_outcome"`
	FileExact    string               `json:"file_exact,omitempty"`
	Symbols      []SymbolSignatureRow `json:"symbols"`
}

// SymbolSignaturesResult is the response of `devmap --json signatures`.
type SymbolSignaturesResult struct {
	Files []FileSignatures `json:"files"`
}

// SymbolSignatures invokes `devmap --json signatures [--rev <rev>] --path <p>...`
// to extract stateless per-symbol `declaration_hash` and `BodySignature.exact`
// hashes without requiring a built SQLite index.
func (c *Client) SymbolSignatures(ctx context.Context, rev string, paths []string) (*SymbolSignaturesResult, error) {
	if len(paths) == 0 {
		return &SymbolSignaturesResult{}, nil
	}
	if rev != "" && (strings.HasPrefix(rev, "-") || strings.ContainsAny(rev, "\x00\r\n")) {
		return nil, fmt.Errorf("signatures --rev needs a revision, got %q", rev)
	}
	args := make([]string, 0, 1+2+len(paths)*2)
	args = append(args, "signatures")
	if rev != "" {
		args = append(args, "--rev", rev)
	}
	for _, p := range paths {
		if err := checkRepoPath(p); err != nil {
			return nil, fmt.Errorf("signatures --path %q: %w", p, err)
		}
		args = append(args, "--path", p)
	}
	var raw json.RawMessage
	if _, err := c.decode(ctx, &raw, c.Timeout, args...); err != nil {
		return nil, err
	}
	var out SymbolSignaturesResult
	if err := json.Unmarshal(raw, &out); err != nil {
		return nil, fmt.Errorf("devmap signatures returned unparseable output: %w", err)
	}
	return &out, nil
}
