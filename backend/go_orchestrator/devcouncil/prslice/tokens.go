package prslice

import (
	"fmt"
	"sort"
	"strings"
)

const (
	// bytesPerToken matches DevMap's token estimation unit (4 bytes per token).
	bytesPerToken = 4

	// Framing overhead per packed item (markdown header/fence tokens).
	hunkOverheadTokens   = 8
	defOverheadTokens    = 10
	callerOverheadTokens = 8
)

// EstimateTokens returns a deterministic token estimate for text using
// ceil(len(text) / 4), returning 0 for empty strings.
func EstimateTokens(text string) int {
	if len(text) == 0 {
		return 0
	}
	return (len(text) + bytesPerToken - 1) / bytesPerToken
}

func estimateHunkTokens(h DiffHunk) int {
	return EstimateTokens(h.FilePath) + EstimateTokens(h.Header) + EstimateTokens(h.Body) + hunkOverheadTokens
}

func estimateDefTokens(d SymbolDefinition) int {
	return EstimateTokens(d.FilePath) + EstimateTokens(d.QualifiedName) + EstimateTokens(d.Source) + defOverheadTokens
}

func estimateCallerTokens(c CallerSnippet) int {
	return EstimateTokens(c.SourceFile) + EstimateTokens(c.SourceSymbol) +
		EstimateTokens(c.TargetFile) + EstimateTokens(c.TargetSymbol) +
		EstimateTokens(c.EdgeKind) + EstimateTokens(c.Snippet) + callerOverheadTokens
}

// Pack deduplicates diff hunks, symbol definitions, and caller snippets and
// packs them deterministically within tokenBudget.
//
// Budget allocation uses a two-pass strategy:
//  1. Primary shares: 50% diff hunks, 30% symbol definitions, 20% callers,
//     so large diffs do not starve symbol/caller context and vice versa.
//  2. Surplus redistribution: any unused tokens from under-filled sections are
//     reclaimed in priority order (diff hunks -> definitions -> callers).
//
// Invariants guaranteed on the returned Slice:
//   - TokensUsed <= TokenBudget (for any positive TokenBudget)
//   - Shown + Hidden == Total (both top-level and per-section)
//   - Truncated == (Hidden > 0 || Explore.OmittedSeeds > 0 || DiffTruncated)
func Pack(
	tokenBudget int,
	index IndexIdentity,
	hunks []DiffHunk,
	defs []SymbolDefinition,
	callers []CallerSnippet,
	explore ExploreSummary,
	diffTruncated bool,
	withheldPaths []string,
	omittedSeedNames []string,
	completeness GraphCompleteness,
) *Slice {
	if tokenBudget < 0 {
		tokenBudget = 0
	}

	dedupHunks := deduplicateHunks(hunks)
	dedupDefs := deduplicateDefinitions(defs)
	dedupCallers := deduplicateCallers(callers, dedupDefs)

	// Primary budget shares (50% diff, 30% defs, 20% callers).
	diffShare := (tokenBudget * 50) / 100
	defShare := (tokenBudget * 30) / 100
	callerShare := tokenBudget - diffShare - defShare

	hunkPacked := make([]bool, len(dedupHunks))
	defPacked := make([]bool, len(dedupDefs))
	callerPacked := make([]bool, len(dedupCallers))

	diffUsed := 0
	for i, h := range dedupHunks {
		if diffUsed+h.Tokens <= diffShare {
			hunkPacked[i] = true
			diffUsed += h.Tokens
		}
	}

	defUsed := 0
	for i, d := range dedupDefs {
		if defUsed+d.Tokens <= defShare {
			defPacked[i] = true
			defUsed += d.Tokens
		}
	}

	callerUsed := 0
	for i, c := range dedupCallers {
		if callerUsed+c.Tokens <= callerShare {
			callerPacked[i] = true
			callerUsed += c.Tokens
		}
	}

	// Second pass: redistribute leftover tokens in priority order
	// (diff hunks -> definitions -> callers).
	remaining := tokenBudget - (diffUsed + defUsed + callerUsed)

	for i, h := range dedupHunks {
		if !hunkPacked[i] && h.Tokens <= remaining {
			hunkPacked[i] = true
			diffUsed += h.Tokens
			remaining -= h.Tokens
		}
	}
	for i, d := range dedupDefs {
		if !defPacked[i] && d.Tokens <= remaining {
			defPacked[i] = true
			defUsed += d.Tokens
			remaining -= d.Tokens
		}
	}
	for i, c := range dedupCallers {
		if !callerPacked[i] && c.Tokens <= remaining {
			callerPacked[i] = true
			callerUsed += c.Tokens
			remaining -= c.Tokens
		}
	}

	packedHunks := make([]DiffHunk, 0, len(dedupHunks))
	for i, h := range dedupHunks {
		if hunkPacked[i] {
			packedHunks = append(packedHunks, h)
		}
	}
	packedDefs := make([]SymbolDefinition, 0, len(dedupDefs))
	for i, d := range dedupDefs {
		if defPacked[i] {
			packedDefs = append(packedDefs, d)
		}
	}
	packedCallers := make([]CallerSnippet, 0, len(dedupCallers))
	for i, c := range dedupCallers {
		if callerPacked[i] {
			packedCallers = append(packedCallers, c)
		}
	}

	diffSummary := makeCountSummary(len(packedHunks), len(dedupHunks), diffUsed)
	defSummary := makeCountSummary(len(packedDefs), len(dedupDefs), defUsed)
	callerSummary := makeCountSummary(len(packedCallers), len(dedupCallers), callerUsed)

	totalShown := diffSummary.Shown + defSummary.Shown + callerSummary.Shown
	totalItems := diffSummary.Total + defSummary.Total + callerSummary.Total
	totalHidden := totalItems - totalShown
	totalTokens := diffUsed + defUsed + callerUsed

	sortedWithheld := uniqueSortedStrings(withheldPaths)
	omittedCopy := append([]string(nil), omittedSeedNames...)

	completeness.BlastSignals = uniqueSortedStrings(completeness.BlastSignals)
	completeness.ExploreDegraded = uniqueSortedStrings(completeness.ExploreDegraded)
	completeness.Reasons = uniqueSortedStrings(completeness.Reasons)
	completeness.Complete = completeness.BlastComplete &&
		!completeness.BlastUnattributedMismatch &&
		!completeness.ExploreWalkIncomplete &&
		!completeness.ExploreTruncated &&
		completeness.ExploreHidden == 0 &&
		!completeness.ExploreStale &&
		len(completeness.ExploreDegraded) == 0 &&
		len(completeness.Reasons) == 0

	return &Slice{
		Schema:             SchemaVersion,
		Index:              index,
		TokenBudget:        tokenBudget,
		TokensUsed:         totalTokens,
		Shown:              totalShown,
		Hidden:             totalHidden,
		Total:              totalItems,
		Truncated:          totalHidden > 0 || explore.OmittedSeeds > 0 || diffTruncated,
		DiffTruncated:      diffTruncated,
		GraphCompleteness:  completeness,
		Explore:            explore,
		DiffHunks:          packedHunks,
		DiffSummary:        diffSummary,
		Definitions:        packedDefs,
		DefinitionsSummary: defSummary,
		Callers:            packedCallers,
		CallersSummary:     callerSummary,
		WithheldPaths:      sortedWithheld,
		OmittedSeedNames:   omittedCopy,
	}
}

func makeCountSummary(shown, total, tokensUsed int) CountSummary {
	hidden := total - shown
	return CountSummary{
		Shown:      shown,
		Hidden:     hidden,
		Total:      total,
		Truncated:  hidden > 0,
		TokensUsed: tokensUsed,
	}
}

func deduplicateHunks(hunks []DiffHunk) []DiffHunk {
	seen := make(map[string]struct{}, len(hunks))
	out := make([]DiffHunk, 0, len(hunks))
	for _, h := range hunks {
		key := fmt.Sprintf("%s\x00%s\x00%s", h.FilePath, h.Header, h.Body)
		if _, dup := seen[key]; dup {
			continue
		}
		seen[key] = struct{}{}
		if h.Tokens <= 0 {
			h.Tokens = estimateHunkTokens(h)
		}
		out = append(out, h)
	}
	return out
}

func deduplicateDefinitions(defs []SymbolDefinition) []SymbolDefinition {
	seen := make(map[string]struct{}, len(defs))
	out := make([]SymbolDefinition, 0, len(defs))
	for _, d := range defs {
		key := definitionKey(d)
		if _, dup := seen[key]; dup {
			continue
		}
		seen[key] = struct{}{}
		if d.Tokens <= 0 {
			d.Tokens = estimateDefTokens(d)
		}
		out = append(out, d)
	}
	return out
}

func definitionKey(d SymbolDefinition) string {
	if strings.TrimSpace(d.ID) != "" {
		return d.ID
	}
	return fmt.Sprintf("%s::%s:%d-%d", d.FilePath, d.QualifiedName, d.StartLine, d.EndLine)
}

func deduplicateCallers(callers []CallerSnippet, defs []SymbolDefinition) []CallerSnippet {
	// Track already-included definitions so we do not emit self-edge noise.
	defKeys := make(map[string]struct{}, len(defs))
	for _, d := range defs {
		defKeys[d.FilePath+"::"+d.QualifiedName] = struct{}{}
		if d.SymbolName != "" {
			defKeys[d.FilePath+"::"+d.SymbolName] = struct{}{}
		}
	}

	seen := make(map[string]struct{}, len(callers))
	out := make([]CallerSnippet, 0, len(callers))
	for _, c := range callers {
		// Skip self-calls where source and target are identical.
		if c.SourceFile == c.TargetFile && c.SourceSymbol == c.TargetSymbol {
			continue
		}
		key := fmt.Sprintf("%s\x00%s\x00%s\x00%s\x00%s",
			c.SourceFile, c.SourceSymbol, c.TargetFile, c.TargetSymbol, c.EdgeKind)
		if _, dup := seen[key]; dup {
			continue
		}
		seen[key] = struct{}{}
		// If the caller is itself already represented in definitions, omit any
		// redundant snippet body while keeping the call-graph edge reference.
		if _, hasDef := defKeys[c.SourceFile+"::"+c.SourceSymbol]; hasDef {
			c.Snippet = ""
		}
		if c.Tokens <= 0 {
			c.Tokens = estimateCallerTokens(c)
		}
		out = append(out, c)
	}
	return out
}

func uniqueSortedStrings(in []string) []string {
	if len(in) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(in))
	out := make([]string, 0, len(in))
	for _, s := range in {
		if s == "" {
			continue
		}
		if _, ok := seen[s]; ok {
			continue
		}
		seen[s] = struct{}{}
		out = append(out, s)
	}
	sort.Strings(out)
	return out
}
