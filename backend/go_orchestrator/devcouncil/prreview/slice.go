// Package prreview implements DevCouncil's native Go multi-persona pull request
// review engine, DevMap call-graph context slicing, incremental re-push diffing,
// and bounded opt-in auto-fix verification loop using the shared Go LLM and
// schema v3 budget ledger module (github.com/bharathvbcr/DevCouncil/backend/llm).
package prreview

import (
	"fmt"
	"sort"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// DefaultMaxSliceBytes bounds the sliced prompt context emitted to reviewer
// personas so large PRs stay bounded.
const DefaultMaxSliceBytes = 48_000

// DiffHunk represents one unified diff hunk within a single file.
type DiffHunk struct {
	FilePath string   `json:"file_path"`
	OldStart int      `json:"old_start"`
	OldLines int      `json:"old_lines"`
	NewStart int      `json:"new_start"`
	NewLines int      `json:"new_lines"`
	Header   string   `json:"header"`
	Lines    []string `json:"lines"`
}

// SliceOptions configures DevMap call-graph context slicing and incremental
// re-push diffing.
type SliceOptions struct {
	// PreviousHeadSHA is the previously reviewed commit SHA on a PR synchronize
	// re-push. When non-empty alongside IncrementalDiff, only newly changed hunks
	// are sent to reviewer personas.
	PreviousHeadSHA string
	// IncrementalDiff is the unified diff between PreviousHeadSHA and HeadSHA.
	IncrementalDiff string
	// MaxBytes caps the rendered PromptText size (defaults to DefaultMaxSliceBytes).
	MaxBytes int
	// ContextLines bounds unchanged context lines retained around +/- changes
	// inside each hunk (default 1).
	ContextLines int
}

// SlicedContext is the compact, call-graph-scoped context handed to each
// independent reviewer persona.
type SlicedContext struct {
	Incremental       bool       `json:"incremental"`
	Files             []string   `json:"files"`
	ChangedHunks      []DiffHunk `json:"changed_hunks"`
	ImpactedSymbols   []string   `json:"impacted_symbols"`
	AffectedTests     []string   `json:"affected_tests"`
	PromptText        string     `json:"prompt_text"`
	RawBytes          int        `json:"raw_bytes"`
	SlicedBytes       int        `json:"sliced_bytes"`
	TokenReductionPct float64    `json:"token_reduction_pct"`
}

// SliceContext builds a compact review prompt containing only changed hunks
// (narrowed to IncrementalDiff on PR re-pushes) and impacted DevMap call-graph
// symbols, trimming extraneous unchanged lines.
func SliceContext(fullDiff string, blast *devmap.Blast, opts SliceOptions) SlicedContext {
	maxBytes := opts.MaxBytes
	if maxBytes <= 0 {
		maxBytes = DefaultMaxSliceBytes
	}
	ctxLines := opts.ContextLines
	if ctxLines <= 0 {
		ctxLines = 1
	}

	rawBytes := len(fullDiff)
	targetDiff := fullDiff
	incremental := false
	if strings.TrimSpace(opts.IncrementalDiff) != "" {
		targetDiff = opts.IncrementalDiff
		incremental = true
	}

	hunks := ParseUnifiedDiff(targetDiff)
	compacted := make([]DiffHunk, 0, len(hunks))
	fileSet := make(map[string]struct{}, len(hunks))
	for _, h := range hunks {
		ch := compactHunk(h, ctxLines)
		if len(ch.Lines) == 0 {
			continue
		}
		compacted = append(compacted, ch)
		if ch.FilePath != "" {
			fileSet[ch.FilePath] = struct{}{}
		}
	}

	files := make([]string, 0, len(fileSet))
	for f := range fileSet {
		files = append(files, f)
	}
	sort.Strings(files)

	impactedSet := make(map[string]struct{})
	testSet := make(map[string]struct{})
	if blast != nil {
		for _, s := range blast.Seeds {
			if len(fileSet) == 0 || inSet(fileSet, s.FilePath) {
				impactedSet[fmt.Sprintf("seed %s (%s:%d-%d)", s.QualifiedName, s.FilePath, s.StartLine, s.EndLine)] = struct{}{}
			}
		}
		for _, imp := range blast.Impacted {
			impactedSet[fmt.Sprintf("caller[d=%d] %s (%s)", imp.Distance, imp.QualifiedName, imp.FilePath)] = struct{}{}
		}
		for _, t := range blast.Tests {
			if strings.TrimSpace(t.Path) != "" {
				testSet[t.Path] = struct{}{}
			}
		}
	}

	impacted := make([]string, 0, len(impactedSet))
	for s := range impactedSet {
		impacted = append(impacted, s)
	}
	sort.Strings(impacted)

	tests := make([]string, 0, len(testSet))
	for t := range testSet {
		tests = append(tests, t)
	}
	sort.Strings(tests)

	var b strings.Builder
	if incremental && strings.TrimSpace(opts.PreviousHeadSHA) != "" {
		fmt.Fprintf(&b, "Incremental re-push slice since %s\n", opts.PreviousHeadSHA)
	}
	if len(impacted) > 0 {
		b.WriteString("Impacted call-graph symbols:\n")
		for _, sym := range impacted {
			b.WriteString("- ")
			b.WriteString(sym)
			b.WriteByte('\n')
		}
	}
	if len(tests) > 0 {
		b.WriteString("Affected tests:\n")
		for _, tp := range tests {
			b.WriteString("- ")
			b.WriteString(tp)
			b.WriteByte('\n')
		}
	}
	b.WriteString("Changed hunks:\n")
	for _, h := range compacted {
		fmt.Fprintf(&b, "--- %s %s\n", h.FilePath, h.Header)
		for _, line := range h.Lines {
			b.WriteString(line)
			b.WriteByte('\n')
		}
	}

	// Hunk lines are sent verbatim: comment stripping erased build
	// constraints, compiler directives and attributes that change semantics.
	promptText := b.String()
	if len(promptText) > maxBytes {
		promptText = promptText[:maxBytes]
	}

	slicedBytes := len(promptText)
	var reduction float64
	if rawBytes > 0 && slicedBytes < rawBytes {
		reduction = (1.0 - float64(slicedBytes)/float64(rawBytes)) * 100.0
	}

	return SlicedContext{
		Incremental:       incremental,
		Files:             files,
		ChangedHunks:      compacted,
		ImpactedSymbols:   impacted,
		AffectedTests:     tests,
		PromptText:        promptText,
		RawBytes:          rawBytes,
		SlicedBytes:       slicedBytes,
		TokenReductionPct: reduction,
	}
}

// ParseUnifiedDiff parses a git unified diff into structured file hunks.
func ParseUnifiedDiff(diffText string) []DiffHunk {
	lines := strings.Split(diffText, "\n")
	var (
		out         []DiffHunk
		currentFile string
		current     *DiffHunk
	)
	flush := func() {
		if current != nil {
			out = append(out, *current)
			current = nil
		}
	}

	for _, line := range lines {
		switch {
		case strings.HasPrefix(line, "diff --git "):
			flush()
			currentFile = ""
		case strings.HasPrefix(line, "+++ "):
			path := strings.TrimSpace(strings.TrimPrefix(line, "+++ "))
			path = strings.TrimPrefix(path, "b/")
			if path != "/dev/null" {
				currentFile = path
			}
		case strings.HasPrefix(line, "@@ "):
			flush()
			oldStart, oldLines, newStart, newLines := parseHunkHeader(line)
			current = &DiffHunk{
				FilePath: currentFile,
				OldStart: oldStart,
				OldLines: oldLines,
				NewStart: newStart,
				NewLines: newLines,
				Header:   line,
			}
		default:
			if current != nil {
				if strings.HasPrefix(line, "+") || strings.HasPrefix(line, "-") || strings.HasPrefix(line, " ") {
					current.Lines = append(current.Lines, line)
				}
			}
		}
	}
	flush()
	return out
}

func parseHunkHeader(header string) (oldStart, oldLines, newStart, newLines int) {
	// Format: @@ -a,b +c,d @@ optional context
	rest := strings.TrimPrefix(header, "@@ ")
	idx := strings.Index(rest, " @@")
	if idx > 0 {
		rest = rest[:idx]
	}
	parts := strings.Fields(rest)
	for _, p := range parts {
		if strings.HasPrefix(p, "-") {
			oldStart, oldLines = parseRange(strings.TrimPrefix(p, "-"))
		} else if strings.HasPrefix(p, "+") {
			newStart, newLines = parseRange(strings.TrimPrefix(p, "+"))
		}
	}
	return
}

func parseRange(s string) (int, int) {
	a, b, ok := strings.Cut(s, ",")
	start, _ := strconv.Atoi(a)
	if !ok {
		return start, 1
	}
	count, _ := strconv.Atoi(b)
	return start, count
}

// compactHunk keeps only changed (+/-) lines plus at most ctxLines of adjacent
// unchanged context lines, trimming bloat from large hunks.
func compactHunk(h DiffHunk, ctxLines int) DiffHunk {
	if len(h.Lines) == 0 {
		return h
	}
	keep := make([]bool, len(h.Lines))
	for i, l := range h.Lines {
		if strings.HasPrefix(l, "+") || strings.HasPrefix(l, "-") {
			for j := max(0, i-ctxLines); j <= min(len(h.Lines)-1, i+ctxLines); j++ {
				keep[j] = true
			}
		}
	}
	out := make([]string, 0, len(h.Lines))
	for i, l := range h.Lines {
		if keep[i] {
			out = append(out, l)
		}
	}
	h.Lines = out
	return h
}

func inSet(m map[string]struct{}, k string) bool {
	_, ok := m[k]
	return ok
}
