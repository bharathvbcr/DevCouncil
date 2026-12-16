package prgate

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"slices"
	"sort"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

// RenderJSON renders the deterministic `devcouncil.pr_gate/v1` JSON report.
func RenderJSON(r Report) ([]byte, error) {
	b, err := json.MarshalIndent(r, "", "  ")
	if err != nil {
		return nil, err
	}
	return append(b, '\n'), nil
}

// sanitizeCodeSpanInner turns an untrusted repository path into a single-line
// string safe to wrap inside a single-backtick Markdown code span:
//   - invalid/escaping paths (absolute, `..`, NUL, backslash) become `[invalid-path]`;
//   - control chars (`\r`, `\n`, `\t`, etc.) become `\xNN`;
//   - backticks become `\x60` so nothing can break out of the code span;
//   - `<` and `>` become `\x3c` and `\x3e`, and `::` becomes `\x3a\x3a`;
//   - pipes (`|`) are escaped as `\|` when tableCell is true so GFM tables
//     cannot split on a pipe inside a code span.
//
// Inside a backtick code span, GitHub never expands `@mentions`, `www.evil.tld`
// autolinks, HTML entities, or Markdown emphasis.
func sanitizeCodeSpanInner(p string, tableCell bool) string {
	if p != "[withheld-secret-path]" {
		if err := gitrev.CheckRepoPath(p); err != nil {
			return "[invalid-path]"
		}
	}
	var b strings.Builder
	b.Grow(len(p))
	for i := 0; i < len(p); i++ {
		c := p[i]
		switch {
		case c < 0x20 || c == 0x7f:
			fmt.Fprintf(&b, "\\x%02x", c)
		case c == '`':
			b.WriteString("\\x60")
		case c == '<':
			b.WriteString("\\x3c")
		case c == '>':
			b.WriteString("\\x3e")
		case c == '|' && tableCell:
			b.WriteString("\\|")
		case c == ':' && i+1 < len(p) && p[i+1] == ':':
			b.WriteString("\\x3a\\x3a")
			i++
		default:
			b.WriteByte(c)
		}
	}
	return b.String()
}

// EscapeMarkdownPath renders an untrusted repository path inside a Markdown
// code span (escaping backticks and control chars; pipes are escaped with `\|`
// for table safety).
func EscapeMarkdownPath(p string) string {
	if p == "" {
		return "-"
	}
	return "`" + sanitizeCodeSpanInner(p, true) + "`"
}

// EscapeMarkdownModulePath renders a repository module directory path inside a
// Markdown code span. Root-level files roll up into ".".
func EscapeMarkdownModulePath(p string) string {
	if p == "" {
		return "-"
	}
	if p == "." {
		return "`.`"
	}
	return "`" + sanitizeCodeSpanInner(p, true) + "`"
}

// sanitizeSymbolCodeSpanInner turns an untrusted symbol name into a bounded,
// single-line string safe to wrap inside a single-backtick Markdown code span:
//   - control chars (`\r`, `\n`, `\t`, etc.) become `\xNN`;
//   - backticks become `\x60` so nothing can break out of the code span;
//   - `<` and `>` become `\x3c` and `\x3e`, and `::` becomes `\x3a\x3a`;
//   - pipes (`|`) are escaped as `\|` when tableCell is true so GFM tables
//     cannot split on a pipe inside a code span.
func sanitizeSymbolCodeSpanInner(s string, tableCell bool) string {
	s = boundUTF8(s, MaxEvidenceBytes)
	var b strings.Builder
	b.Grow(len(s))
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c < 0x20 || c == 0x7f:
			fmt.Fprintf(&b, "\\x%02x", c)
		case c == '`':
			b.WriteString("\\x60")
		case c == '<':
			b.WriteString("\\x3c")
		case c == '>':
			b.WriteString("\\x3e")
		case c == '|' && tableCell:
			b.WriteString("\\|")
		case c == ':' && i+1 < len(s) && s[i+1] == ':':
			b.WriteString("\\x3a\\x3a")
			i++
		default:
			b.WriteByte(c)
		}
	}
	return b.String()
}

// EscapeMarkdownSymbol renders an untrusted symbol name inside a Markdown code
// span (only used when `--blast-detail=symbols` is explicitly enabled).
func EscapeMarkdownSymbol(s string) string {
	if strings.TrimSpace(s) == "" {
		return "-"
	}
	return "`" + sanitizeSymbolCodeSpanInner(s, true) + "`"
}

// EscapeMarkdownModule renders a module directory path (including "." for the
// repository root) inside a Markdown code span. It is the graph-enrichment
// name for EscapeMarkdownModulePath.
func EscapeMarkdownModule(p string) string {
	return EscapeMarkdownModulePath(p)
}

// EscapeMarkdownIdentifier renders an untrusted symbol identifier inside a
// single-backtick Markdown code span, escaping control characters, backticks,
// HTML angle brackets, GitHub Actions `::` tokens, and (in table cells) pipes.
// It shares sanitizeSymbolCodeSpanInner with EscapeMarkdownSymbol, so the
// identifier is also bounded to MaxEvidenceBytes.
func EscapeMarkdownIdentifier(s string, tableCell bool) string {
	if s == "" {
		return "-"
	}
	return "`" + sanitizeSymbolCodeSpanInner(s, tableCell) + "`"
}

// EscapeMarkdownLocation renders an optional path and line number inside a
// single Markdown code span (e.g. “ `pkg/a.go:42` “).
func EscapeMarkdownLocation(p string, line int, tableCell bool) string {
	if p == "" {
		return "-"
	}
	inner := sanitizeCodeSpanInner(p, tableCell)
	if line > 0 {
		inner = inner + ":" + strconv.Itoa(line)
	}
	return "`" + inner + "`"
}

// RenderMarkdown renders the privacy-safe PR comment & GitHub Job Summary.
// Always starts with StickyMarker, contains NO timestamps, NO owner emails,
// NO raw Gap.Description/Evidence/RecommendedFix, emits symbol names ONLY when
// Blast.Detail == BlastDetailSymbols, and is guaranteed to stay strictly under
// 65,536 bytes.
func RenderMarkdown(r Report) string {
	var b strings.Builder
	b.WriteString(StickyMarker)
	b.WriteString("\n### DevCouncil PR Gate: ")
	b.WriteString(outcomeHeadline(r.Outcome))
	b.WriteString("\n\n")

	shortHead := shortSHA(r.HeadSHA)
	if r.Outcome == OutcomeSkipped {
		b.WriteString("Gate mode is `off`; verification was skipped and no commit status is posted.\n")
		return enforceCommentCap(b.String())
	}

	fmt.Fprintf(&b, "- **Outcome:** `%s` (`%s`)\n", safeWord(r.Outcome), StatusContext)
	if shortHead != "" {
		fmt.Fprintf(&b, "- **Commit:** `%s`\n", shortHead)
	}
	fmt.Fprintf(&b, "- **Mode:** `%s`\n", safeWord(r.Mode))
	if r.AnalysisMode != "" {
		if shortPrev := shortSHA(r.LastReviewedSHA); shortPrev != "" {
			fmt.Fprintf(&b, "- **Analysis scope:** `%s` (prior `%s`)\n", safeWord(r.AnalysisMode), shortPrev)
		} else {
			fmt.Fprintf(&b, "- **Analysis scope:** `%s`\n", safeWord(r.AnalysisMode))
		}
	}
	if r.ErrorCode != "" {
		fmt.Fprintf(&b, "- **Error code:** `%s`\n", safeWord(r.ErrorCode))
	}
	fmt.Fprintf(&b, "- **Coverage:** %s\n", safeCoverageLabel(r.Coverage))
	fmt.Fprintf(&b, "- **Blast complete:** %s\n", safeBlastCompleteLabel(r.Blast))
	fmt.Fprintf(&b, "- **Blast policy:** `%s`\n", safeBlastTierLabel(r))
	fmt.Fprintf(&b, "- **Full-suite fallback:** %s\n", safeFullSuiteFallbackLabel(r))
	if len(r.GatesRun) > 0 {
		safeGates := make([]string, 0, len(r.GatesRun))
		for _, g := range r.GatesRun {
			safeGates = append(safeGates, "`"+safeWord(g)+"`")
		}
		fmt.Fprintf(&b, "- **Gates run:** %s\n", strings.Join(safeGates, ", "))
	}

	if r.AllowIncompleteBlast && r.Blast.Available && !r.Blast.Complete {
		b.WriteString("\n> **Warning:** Incomplete blast analysis was allowed via `--allow-incomplete-blast`; impact and affected-test results are a lower bound.\n")
	}

	b.WriteString("\n| Metric | Value |\n| --- | ---: |\n")
	fmt.Fprintf(&b, "| Changed files | %d |\n", r.Summary.ChangedFiles)
	fmt.Fprintf(&b, "| Blocking findings | %d |\n", r.Summary.BlockingFindings)
	fmt.Fprintf(&b, "| Advisory findings | %d |\n", r.Summary.AdvisoryFindings)
	fmt.Fprintf(&b, "| Author `allow-stub` markers | %d |\n", r.Summary.StubAllowed)
	fmt.Fprintf(&b, "| Degraded checks | %d |\n", r.Summary.Degraded)
	fmt.Fprintf(&b, "| Notices | %d |\n", r.Summary.Notices)
	fmt.Fprintf(&b, "| Sensitive config/workflow paths | %d |\n", r.Summary.SensitivePaths)
	fmt.Fprintf(&b, "| Affected test files (DevMap) | %d |\n", r.Summary.AffectedTests)
	fmt.Fprintf(&b, "| Blast complete | %s |\n", safeBlastCompleteLabel(r.Blast))
	if r.Blast.Available {
		fmt.Fprintf(&b, "| Touched symbols (DevMap seeds) | %d |\n", r.Blast.SeedsCount)
		fmt.Fprintf(&b, "| Impacted symbols (DevMap) | %d |\n", r.Blast.ImpactedCount)
	}
	if r.Breaking != nil && r.Breaking.Available {
		fmt.Fprintf(&b, "| Breaking-change blocks | %d |\n", r.Summary.BreakingBlocking)
		fmt.Fprintf(&b, "| Un-updated broken callers | %d |\n", r.Summary.BreakingBrokenCallers)
		fmt.Fprintf(&b, "| Callers updated in diff | %d |\n", r.Summary.BreakingUpdatedCallers)
		fmt.Fprintf(&b, "| API route contract mismatches | %d |\n", r.Summary.BreakingRouteMismatches)
	}
	if r.Summary.MutatingSeeds > 0 {
		fmt.Fprintf(&b, "| Mutating seeds (advisory) | %d |\n", r.Summary.MutatingSeeds)
	}
	if r.Summary.UnrecordedSites > 0 {
		fmt.Fprintf(&b, "| Unrecorded access sites (advisory) | %d |\n", r.Summary.UnrecordedSites)
	}

	fmt.Fprintf(&b, "| Affected tests covered (attested) | %d |\n", r.Summary.AffectedTestsCovered)
	fmt.Fprintf(&b, "| Affected tests missing (attested) | %d |\n", r.Summary.AffectedTestsMissing)
	if r.Summary.AffectedTestsFailed > 0 {
		fmt.Fprintf(&b, "| Affected tests failed (attested) | %d |\n", r.Summary.AffectedTestsFailed)
	}

	if len(r.Blast.AffectedSubsystems) > 0 {
		b.WriteString("\n#### Affected Subsystems\n\n")
		b.WriteString("| Subsystem | Layer | Changed Files | Seeds | Impacted |\n| --- | --- | ---: | ---: | ---: |\n")
		limit := len(r.Blast.AffectedSubsystems)
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			s := r.Blast.AffectedSubsystems[i]
			subLabel := EscapeMarkdownPath(s.Subsystem)
			if s.Subsystem == "." {
				subLabel = "`.`"
			}
			layerLabel := "-"
			if s.Layer != "" {
				layerLabel = "`" + safeWord(s.Layer) + "`"
			}
			fmt.Fprintf(&b, "| %s | %s | %d | %d | %d |\n",
				subLabel, layerLabel, s.ChangedFiles, s.Seeds, s.Impacted)
		}
		if len(r.Blast.AffectedSubsystems) > limit {
			fmt.Fprintf(&b, "\n_... and %d more subsystem(s) omitted._\n", len(r.Blast.AffectedSubsystems)-limit)
		}
	}

	if r.Blast.Available {
		renderBlastSummary(&b, r.Blast, r.Summary.AffectedTests)
	}

	if hasGraphSection(r) {
		renderGraphSection(&b, r)
	}

	if len(r.Findings) > 0 {
		b.WriteString("\n#### Findings\n\n")
		b.WriteString("| Severity | Blocking | Gate | Location | Summary |\n| --- | --- | --- | --- | --- |\n")
		limit := len(r.Findings)
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			f := r.Findings[i]
			loc := EscapeMarkdownLocation(f.Path, f.Line, true)
			blocking := "no"
			if f.Blocking {
				blocking = "yes"
			}
			fmt.Fprintf(&b, "| `%s` | %s | `%s` | %s | %s |\n",
				safeWord(f.Severity), blocking, safeWord(f.GapType), loc, FixedGapMessage(f.GapType))
		}
		if len(r.Findings) > limit {
			fmt.Fprintf(&b, "\n_... and %d more finding(s) omitted._\n", len(r.Findings)-limit)
		}
	}

	if len(r.StubAllowed) > 0 {
		b.WriteString("\n#### Author `allow-stub` Markers\n\n")
		limit := len(r.StubAllowed)
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			s := r.StubAllowed[i]
			fmt.Fprintf(&b, "- %s\n", EscapeMarkdownLocation(s.Path, s.Line, false))
		}
		if len(r.StubAllowed) > limit {
			fmt.Fprintf(&b, "- _... and %d more marker(s) omitted._\n", len(r.StubAllowed)-limit)
		}
	}

	if len(r.Degraded) > 0 {
		b.WriteString("\n#### Degraded Checks\n\n")
		limit := len(r.Degraded)
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			d := r.Degraded[i]
			if d.Path != "" {
				fmt.Fprintf(&b, "- `%s` (%s): %s\n", safeWord(d.Code), EscapeMarkdownPath(d.Path), d.Message)
			} else {
				fmt.Fprintf(&b, "- `%s`: %s\n", safeWord(d.Code), d.Message)
			}
		}
		if len(r.Degraded) > limit {
			fmt.Fprintf(&b, "- _... and %d more degraded item(s) omitted._\n", len(r.Degraded)-limit)
		}
	}

	if len(r.Notices) > 0 {
		b.WriteString("\n#### Notices\n\n")
		limit := len(r.Notices)
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			n := r.Notices[i]
			if n.Path != "" {
				fmt.Fprintf(&b, "- `%s` (%s): %s\n", safeWord(n.Code), EscapeMarkdownPath(n.Path), n.Message)
			} else {
				fmt.Fprintf(&b, "- `%s`: %s\n", safeWord(n.Code), n.Message)
			}
		}
		if len(r.Notices) > limit {
			fmt.Fprintf(&b, "- _... and %d more notice(s) omitted._\n", len(r.Notices)-limit)
		}
	}

	return enforceCommentCap(b.String())
}

// hasGraphSection reports whether bounded graph enrichment produced anything to
// render. Impacted modules and affected test files are rendered once, by
// renderBlastSummary, so they do not open this section on their own.
func hasGraphSection(r Report) bool {
	if r.GraphEnrichment != nil && r.GraphEnrichment.Enabled {
		return len(r.GraphEnrichment.BrokenCallers) > 0 ||
			len(r.GraphEnrichment.Neighbors) > 0 ||
			len(r.GraphEnrichment.CrossModuleDeps) > 0 ||
			len(r.GraphEnrichment.DeadSymbols) > 0
	}
	return false
}

func renderGraphSection(b *strings.Builder, r Report) {
	b.WriteString("\n<details>\n<summary>Call-Graph &amp; Blast-Radius Diff</summary>\n")

	e := r.GraphEnrichment
	if e != nil && e.Enabled {
		symbolsMode := e.Detail == BlastDetailSymbols

		if len(e.BrokenCallers) > 0 {
			b.WriteString("\n#### Broken Callers (Preview)\n\n")
			limit := min(len(e.BrokenCallers), MaxEnrichTableRows)
			if symbolsMode {
				b.WriteString("| Caller File | Caller Symbol | Target File | Target Symbol | Confidence |\n| --- | --- | --- | --- | ---: |\n")
				for i := 0; i < limit; i++ {
					bc := e.BrokenCallers[i]
					fmt.Fprintf(b, "| %s | %s | %s | %s | %.2f |\n",
						EscapeMarkdownPath(bc.CallerFile),
						EscapeMarkdownIdentifier(bc.CallerSymbol, true),
						EscapeMarkdownPath(bc.TargetFile),
						EscapeMarkdownIdentifier(bc.TargetSymbol, true),
						bc.Confidence)
				}
			} else {
				b.WriteString("| Caller File | Target File | Affected Calls |\n| --- | --- | ---: |\n")
				for i := 0; i < limit; i++ {
					bc := e.BrokenCallers[i]
					fmt.Fprintf(b, "| %s | %s | %d |\n",
						EscapeMarkdownPath(bc.CallerFile),
						EscapeMarkdownPath(bc.TargetFile),
						bc.Count)
				}
			}
			if len(e.BrokenCallers) > limit {
				fmt.Fprintf(b, "\n_... and %d more broken caller(s) omitted._\n", len(e.BrokenCallers)-limit)
			}
		}

		if len(e.Neighbors) > 0 {
			b.WriteString("\n#### 1-Hop Call-Graph Neighbors\n\n")
			limit := min(len(e.Neighbors), MaxEnrichTableRows)
			if symbolsMode {
				b.WriteString("| File | Symbol | Callers | Callees |\n| --- | --- | ---: | ---: |\n")
				for i := 0; i < limit; i++ {
					n := e.Neighbors[i]
					fmt.Fprintf(b, "| %s | %s | %d | %d |\n",
						EscapeMarkdownPath(n.FilePath),
						EscapeMarkdownIdentifier(n.Target, true),
						n.CallersCount,
						n.CalleesCount)
				}
			} else {
				b.WriteString("| File | Inbound Callers | Outbound Callees |\n| --- | ---: | ---: |\n")
				for i := 0; i < limit; i++ {
					n := e.Neighbors[i]
					fmt.Fprintf(b, "| %s | %d | %d |\n",
						EscapeMarkdownPath(n.FilePath),
						n.CallersCount,
						n.CalleesCount)
				}
			}
			if len(e.Neighbors) > limit {
				fmt.Fprintf(b, "\n_... and %d more neighbor row(s) omitted._\n", len(e.Neighbors)-limit)
			}
		}

		if len(e.CrossModuleDeps) > 0 {
			b.WriteString("\n#### Cross-Module Dependencies\n\n")
			b.WriteString("| Source Module | Target Module | Edges |\n| --- | --- | ---: |\n")
			limit := min(len(e.CrossModuleDeps), MaxEnrichTableRows)
			for i := 0; i < limit; i++ {
				dep := e.CrossModuleDeps[i]
				fmt.Fprintf(b, "| %s | %s | %d |\n",
					EscapeMarkdownModule(dep.SourceModule),
					EscapeMarkdownModule(dep.TargetModule),
					dep.EdgeCount)
			}
			if len(e.CrossModuleDeps) > limit {
				fmt.Fprintf(b, "\n_... and %d more cross-module edge(s) omitted._\n", len(e.CrossModuleDeps)-limit)
			}
		}

		if len(e.DeadSymbols) > 0 {
			b.WriteString("\n#### Newly Dead Symbols in Changed Files\n\n")
			limit := min(len(e.DeadSymbols), MaxEnrichTableRows)
			if symbolsMode {
				b.WriteString("| File | Symbol | Confidence | Exempt |\n| --- | --- | ---: | --- |\n")
				for i := 0; i < limit; i++ {
					d := e.DeadSymbols[i]
					exempt := "no"
					if d.IsExempt {
						exempt = "yes"
					}
					fmt.Fprintf(b, "| %s | %s | %.2f | %s |\n",
						EscapeMarkdownPath(d.FilePath),
						EscapeMarkdownIdentifier(d.Symbol, true),
						d.Confidence,
						exempt)
				}
			} else {
				b.WriteString("| File | Dead Symbols | Exempt |\n| --- | ---: | ---: |\n")
				for i := 0; i < limit; i++ {
					d := e.DeadSymbols[i]
					fmt.Fprintf(b, "| %s | %d | %d |\n",
						EscapeMarkdownPath(d.FilePath),
						d.Count,
						d.ExemptCount)
				}
			}
			if len(e.DeadSymbols) > limit {
				fmt.Fprintf(b, "\n_... and %d more dead symbol row(s) omitted._\n", len(e.DeadSymbols)-limit)
			}
		}
	}

	b.WriteString("\n</details>\n")
}

// renderBlastSummary renders the blast section. affectedTestsTotal is the full
// count of distinct affected tests (Summary.AffectedTests); blast.AffectedTests
// and blast.AffectedTestDetails are display-capped, so they only bound it below.
func renderBlastSummary(b *strings.Builder, blast BlastQualification, affectedTestsTotal int) {
	if affectedTestsTotal < len(blast.AffectedTests) {
		affectedTestsTotal = len(blast.AffectedTests)
	}
	if affectedTestsTotal < len(blast.AffectedTestDetails) {
		affectedTestsTotal = len(blast.AffectedTestDetails)
	}
	b.WriteString("\n#### Blast Radius Summary\n\n")
	fmt.Fprintf(b, "- **Changed seeds:** %d | **Impacted symbols:** %d | **Affected tests:** %d\n",
		blast.SeedsCount, blast.ImpactedCount, affectedTestsTotal)

	// Surface lower-bound completeness notices directly alongside the blast summary.
	for _, n := range blast.Notices {
		if n.Code == BlastNoticeImpactIncomplete || n.Code == BlastNoticeTestsIncomplete {
			fmt.Fprintf(b, "- **Notice (`%s`):** %s\n", safeWord(n.Code), n.Message)
		}
	}

	if len(blast.ImpactedModules) > 0 {
		b.WriteString("\n##### Impacted Modules\n\n")
		b.WriteString("| Module | Files | Symbols | Nearest Hop | Changed | Test Signal |\n| --- | ---: | ---: | ---: | --- | --- |\n")
		limit := len(blast.ImpactedModules)
		if limit > MaxBlastModules {
			limit = MaxBlastModules
		}
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			m := blast.ImpactedModules[i]
			changed := "no"
			if m.Changed {
				changed = "yes"
			}
			fmt.Fprintf(b, "| %s | %d | %d | %d | %s | `%s` |\n",
				EscapeMarkdownModulePath(m.Path), m.Files, m.Symbols, m.NearestDistance, changed, safeWord(m.TestSignal))
		}
		total := blast.ImpactedModulesCount
		if total < len(blast.ImpactedModules) {
			total = len(blast.ImpactedModules)
		}
		if total > limit {
			fmt.Fprintf(b, "\n_... and %d more module(s) omitted._\n", total-limit)
		}
	}

	if len(blast.ImpactedFiles) > 0 {
		b.WriteString("\n##### Impacted Files\n\n")
		b.WriteString("| File | Symbols | Nearest Hop | Changed |\n| --- | ---: | ---: | --- |\n")
		limit := len(blast.ImpactedFiles)
		if limit > MaxBlastFiles {
			limit = MaxBlastFiles
		}
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			f := blast.ImpactedFiles[i]
			changed := "no"
			if f.Changed {
				changed = "yes"
			}
			fmt.Fprintf(b, "| %s | %d | %d | %s |\n",
				EscapeMarkdownPath(f.Path), f.Symbols, f.NearestDistance, changed)
		}
		total := blast.ImpactedFilesCount
		if total < len(blast.ImpactedFiles) {
			total = len(blast.ImpactedFiles)
		}
		if total > limit {
			fmt.Fprintf(b, "\n_... and %d more file(s) omitted._\n", total-limit)
		}
	}

	if len(blast.AffectedTestDetails) > 0 {
		b.WriteString("\n##### Affected Test Files\n\n")
		b.WriteString("| Test File | Hop Distance |\n| --- | ---: |\n")
		limit := len(blast.AffectedTestDetails)
		if limit > MaxBlastTests {
			limit = MaxBlastTests
		}
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			t := blast.AffectedTestDetails[i]
			fmt.Fprintf(b, "| %s | %d |\n", EscapeMarkdownPath(t.Path), t.Distance)
		}
		if affectedTestsTotal > limit {
			fmt.Fprintf(b, "\n_... and %d more test file(s) omitted._\n", affectedTestsTotal-limit)
		}
	} else if len(blast.AffectedTests) > 0 {
		b.WriteString("\n##### Affected Test Files\n\n")
		limit := len(blast.AffectedTests)
		if limit > MaxBlastTests {
			limit = MaxBlastTests
		}
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			fmt.Fprintf(b, "- %s\n", EscapeMarkdownPath(blast.AffectedTests[i]))
		}
		if affectedTestsTotal > limit {
			fmt.Fprintf(b, "- _... and %d more test file(s) omitted._\n", affectedTestsTotal-limit)
		}
	}

	if blast.Detail == BlastDetailSymbols && len(blast.Seeds) > 0 {
		b.WriteString("\n##### Changed Seed Symbols\n\n")
		b.WriteString("| Symbol | File | Lines | Changed Lines | Deletion Only |\n| --- | --- | --- | ---: | --- |\n")
		limit := len(blast.Seeds)
		if limit > MaxBlastSymbols {
			limit = MaxBlastSymbols
		}
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			s := blast.Seeds[i]
			lines := "-"
			if s.StartLine > 0 && s.EndLine >= s.StartLine {
				if s.StartLine == s.EndLine {
					lines = strconv.Itoa(s.StartLine)
				} else {
					lines = fmt.Sprintf("%d-%d", s.StartLine, s.EndLine)
				}
			}
			delOnly := "no"
			if s.DeletionOnly {
				delOnly = "yes"
			}
			fmt.Fprintf(b, "| %s | %s | %s | %d | %s |\n",
				EscapeMarkdownSymbol(s.QualifiedName), EscapeMarkdownPath(s.FilePath), lines, s.ChangedLines, delOnly)
		}
		total := blast.SeedsCount
		if total < len(blast.Seeds) {
			total = len(blast.Seeds)
		}
		if total > limit {
			fmt.Fprintf(b, "\n_... and %d more seed symbol(s) omitted._\n", total-limit)
		}
	}

	if blast.Detail == BlastDetailSymbols && len(blast.ImpactedSymbols) > 0 {
		b.WriteString("\n##### Impacted Symbols\n\n")
		b.WriteString("| Symbol | File | Hop Distance |\n| --- | --- | ---: |\n")
		limit := len(blast.ImpactedSymbols)
		if limit > MaxBlastSymbols {
			limit = MaxBlastSymbols
		}
		if limit > MaxMarkdownRows {
			limit = MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			im := blast.ImpactedSymbols[i]
			fmt.Fprintf(b, "| %s | %s | %d |\n",
				EscapeMarkdownSymbol(im.QualifiedName), EscapeMarkdownPath(im.FilePath), im.Distance)
		}
		total := blast.ImpactedCount
		if total < len(blast.ImpactedSymbols) {
			total = len(blast.ImpactedSymbols)
		}
		if total > limit {
			fmt.Fprintf(b, "\n_... and %d more impacted symbol(s) omitted._\n", total-limit)
		}
	}
}

func outcomeHeadline(outcome string) string {
	switch outcome {
	case OutcomeSuccess:
		return "Passed"
	case OutcomeFailure:
		return "Blocked"
	case OutcomeError:
		return "Error / Degraded"
	case OutcomeSkipped:
		return "Skipped"
	default:
		return "Error"
	}
}

func safeCoverageLabel(c CoverageSummary) string {
	if c.Measured {
		return "measured"
	}
	return "not measured"
}

func safeBlastCompleteLabel(b BlastQualification) string {
	if !b.Available || b.Error {
		return "unavailable"
	}
	if b.Complete {
		return "yes"
	}
	return "no"
}

func safeBlastTierLabel(r Report) string {
	tier := r.BlastCompletenessTier
	if tier == "" {
		tier = r.Blast.CompletenessTier
	}
	if tier == "" {
		return BlastCompletenessTierDefault
	}
	return safeWord(tier)
}

func safeFullSuiteFallbackLabel(r Report) string {
	state := r.FullSuiteFallback
	if state == "" {
		state = r.Blast.FullSuiteFallback
	}
	switch state {
	case FullSuiteFallbackApplied:
		if r.Blast.FallbackResolved > 0 {
			return fmt.Sprintf("applied (%d gap(s) resolved)", r.Blast.FallbackResolved)
		}
		return "applied"
	case FullSuiteFallbackVerified:
		return "verified"
	default:
		if r.FullSuiteVerified || r.Blast.FullSuiteVerified {
			return "verified"
		}
		return "not supplied"
	}
}

func shortSHA(sha string) string {
	if !gitrev.IsFullSHA(sha) {
		return ""
	}
	if len(sha) > 12 {
		return sha[:12]
	}
	return sha
}

func enforceCommentCap(s string) string {
	if len(s) <= MaxCommentBytes {
		return s
	}
	const footer = "\n\n_(Report truncated to fit GitHub comment size limit.)_\n"
	limit := MaxCommentBytes - len(footer)
	if limit < 0 {
		limit = 0
	}
	cut := limit
	if nl := strings.LastIndexByte(s[:cut], '\n'); nl > 0 {
		cut = nl
	}
	return s[:cut] + footer
}

// RenderAnnotations emits GitHub Actions workflow annotations (`::error`,
// `::warning`, `::notice`) using gitrev.AnnotateAt, capped at MaxAnnotations (50).
func RenderAnnotations(r Report) []string {
	if r.Outcome == OutcomeSkipped {
		return []string{}
	}
	var all []string

	if r.ErrorCode != "" && r.ErrorCode != "degraded" {
		all = append(all, gitrev.AnnotateAt("error", "", 0, "devcouncil/pr-gate",
			fmt.Sprintf("PR gate error (%s).", safeWord(r.ErrorCode))))
	}

	for _, f := range r.Findings {
		level := "warning"
		if f.Blocking {
			level = "error"
		}
		file := safeAnnotationPath(f.Path)
		all = append(all, gitrev.AnnotateAt(level, file, f.Line, "devcouncil/"+safeWord(f.GapType), FixedGapMessage(f.GapType)))
	}

	for _, d := range r.Degraded {
		file := safeAnnotationPath(d.Path)
		all = append(all, gitrev.AnnotateAt("error", file, 0, "devcouncil/"+safeWord(d.Code), d.Message))
	}

	for _, n := range r.Notices {
		file := safeAnnotationPath(n.Path)
		all = append(all, gitrev.AnnotateAt("notice", file, 0, "devcouncil/"+safeWord(n.Code), n.Message))
	}

	if len(all) <= MaxAnnotations {
		return all
	}
	omitted := len(all) - (MaxAnnotations - 1)
	capped := append([]string(nil), all[:MaxAnnotations-1]...)
	capped = append(capped, gitrev.Annotate("notice", fmt.Sprintf("%d additional annotation(s) omitted (cap %d).", omitted, MaxAnnotations)))
	return capped
}

func safeAnnotationPath(p string) string {
	if p == "" || p == "[withheld-secret-path]" {
		return ""
	}
	if err := gitrev.CheckRepoPath(p); err != nil {
		return ""
	}
	return p
}

// SARIF 2.1.0 minimal schema structs.
type sarifLog struct {
	Schema  string     `json:"$schema"`
	Version string     `json:"version"`
	Runs    []sarifRun `json:"runs"`
}

type sarifRun struct {
	Tool    sarifTool     `json:"tool"`
	Results []sarifResult `json:"results"`
}

type sarifTool struct {
	Driver sarifDriver `json:"driver"`
}

type sarifDriver struct {
	Name  string      `json:"name"`
	Rules []sarifRule `json:"rules"`
}

type sarifRule struct {
	ID               string       `json:"id"`
	ShortDescription sarifMessage `json:"shortDescription"`
}

type sarifResult struct {
	RuleID    string          `json:"ruleId"`
	Level     string          `json:"level"`
	Message   sarifMessage    `json:"message"`
	Locations []sarifLocation `json:"locations,omitempty"`
}

type sarifMessage struct {
	Text string `json:"text"`
}

type sarifLocation struct {
	PhysicalLocation sarifPhysicalLocation `json:"physicalLocation"`
}

type sarifPhysicalLocation struct {
	ArtifactLocation sarifArtifactLocation `json:"artifactLocation"`
	Region           *sarifRegion          `json:"region,omitempty"`
}

type sarifArtifactLocation struct {
	URI string `json:"uri"`
}

type sarifRegion struct {
	StartLine int `json:"startLine"`
}

// RenderSARIF renders a deterministic SARIF 2.1.0 document containing findings,
// degraded checks, and note-level notices using ONLY fixed per-gate messages and
// URI-encoded relative paths.
func RenderSARIF(r Report) ([]byte, error) {
	rulesMap := map[string]sarifRule{}
	results := make([]sarifResult, 0, len(r.Findings)+len(r.Degraded)+len(r.Notices))

	addRule := func(id, desc string) {
		if _, exists := rulesMap[id]; !exists {
			rulesMap[id] = sarifRule{
				ID:               id,
				ShortDescription: sarifMessage{Text: desc},
			}
		}
	}

	if r.ErrorCode != "" && r.ErrorCode != "degraded" {
		ruleID := "error/" + safeWord(r.ErrorCode)
		msg := fmt.Sprintf("PR gate could not complete verification (%s).", safeWord(r.ErrorCode))
		addRule(ruleID, msg)
		results = append(results, sarifResult{
			RuleID:  ruleID,
			Level:   "error",
			Message: sarifMessage{Text: msg},
		})
	}

	for _, f := range r.Findings {
		ruleID := "gate/" + safeWord(f.GapType)
		msg := FixedGapMessage(f.GapType)
		addRule(ruleID, msg)
		level := "warning"
		if f.Blocking {
			level = "error"
		} else if f.Severity == "low" {
			level = "note"
		}
		res := sarifResult{
			RuleID:  ruleID,
			Level:   level,
			Message: sarifMessage{Text: msg},
		}
		if uri := sarifURI(f.Path); uri != "" {
			loc := sarifPhysicalLocation{ArtifactLocation: sarifArtifactLocation{URI: uri}}
			if f.Line > 0 {
				loc.Region = &sarifRegion{StartLine: f.Line}
			}
			res.Locations = []sarifLocation{{PhysicalLocation: loc}}
		}
		results = append(results, res)
	}

	for _, d := range r.Degraded {
		ruleID := "degraded/" + safeWord(d.Code)
		addRule(ruleID, d.Message)
		res := sarifResult{
			RuleID:  ruleID,
			Level:   "error",
			Message: sarifMessage{Text: d.Message},
		}
		if uri := sarifURI(d.Path); uri != "" {
			res.Locations = []sarifLocation{{
				PhysicalLocation: sarifPhysicalLocation{
					ArtifactLocation: sarifArtifactLocation{URI: uri},
				},
			}}
		}
		results = append(results, res)
	}

	if r.AllowIncompleteBlast && r.Blast.Available && !r.Blast.Complete {
		ruleID := "notice/blast_incomplete_waiver"
		msg := "Incomplete blast analysis was allowed via --allow-incomplete-blast; impact and affected-test results are a lower bound."
		addRule(ruleID, msg)
		results = append(results, sarifResult{
			RuleID:  ruleID,
			Level:   "note",
			Message: sarifMessage{Text: msg},
		})
	}

	for _, n := range r.Notices {
		ruleID := "notice/" + safeWord(n.Code)
		addRule(ruleID, n.Message)
		res := sarifResult{
			RuleID:  ruleID,
			Level:   "note",
			Message: sarifMessage{Text: n.Message},
		}
		if uri := sarifURI(n.Path); uri != "" {
			res.Locations = []sarifLocation{{
				PhysicalLocation: sarifPhysicalLocation{
					ArtifactLocation: sarifArtifactLocation{URI: uri},
				},
			}}
		}
		results = append(results, res)
	}

	rules := make([]sarifRule, 0, len(rulesMap))
	for _, rule := range rulesMap {
		rules = append(rules, rule)
	}
	sort.Slice(rules, func(i, j int) bool { return rules[i].ID < rules[j].ID })

	doc := sarifLog{
		Schema:  "https://json.schemastore.org/sarif-2.1.0.json",
		Version: "2.1.0",
		Runs: []sarifRun{{
			Tool: sarifTool{
				Driver: sarifDriver{
					Name:  "devcouncil-pr-gate",
					Rules: rules,
				},
			},
			Results: results,
		}},
	}
	b, err := json.MarshalIndent(doc, "", "  ")
	if err != nil {
		return nil, err
	}
	return append(b, '\n'), nil
}

// sarifURI encodes each segment of a validated repo-relative path for SARIF
// artifactLocation.uri. Invalid or withheld paths return "".
func sarifURI(p string) string {
	if p == "" || p == "[withheld-secret-path]" {
		return ""
	}
	if err := gitrev.CheckRepoPath(p); err != nil {
		return ""
	}
	parts := strings.Split(p, "/")
	for i, part := range parts {
		parts[i] = url.PathEscape(part)
	}
	return strings.Join(parts, "/")
}

// ScrubbedReport wraps a Report that has been unmarshaled from egress-scrubbed
// JSON inside RenderScrubbed. Because the underlying report field is unexported,
// callers outside package prgate cannot construct a populated ScrubbedReport
// from a raw Report, enforcing the egress redaction boundary at compile time.
type ScrubbedReport struct {
	report Report
}

// Report returns a read-only copy of the egress-scrubbed Report.
func (s ScrubbedReport) Report() Report {
	cp := s.report
	cp.GatesRun = slices.Clone(s.report.GatesRun)
	cp.Blast.AffectedTests = slices.Clone(s.report.Blast.AffectedTests)
	cp.Blast.AffectedSubsystems = slices.Clone(s.report.Blast.AffectedSubsystems)
	cp.Blast.AffectedLayers = slices.Clone(s.report.Blast.AffectedLayers)
	cp.Blast.Degraded = slices.Clone(s.report.Blast.Degraded)
	cp.Blast.Notices = slices.Clone(s.report.Blast.Notices)
	if s.report.Breaking != nil {
		b := *s.report.Breaking
		cp.Breaking = &b
	}
	if s.report.DiffCheck != nil {
		d := *s.report.DiffCheck
		cp.DiffCheck = &d
	}
	if s.report.Structural != nil {
		st := *s.report.Structural
		st.DegradedCodes = slices.Clone(s.report.Structural.DegradedCodes)
		cp.Structural = &st
	}
	cp.Findings = slices.Clone(s.report.Findings)
	cp.StubAllowed = slices.Clone(s.report.StubAllowed)
	cp.Degraded = slices.Clone(s.report.Degraded)
	cp.Notices = slices.Clone(s.report.Notices)
	cp.SensitivePaths = slices.Clone(s.report.SensitivePaths)
	cp.DependencyPaths = slices.Clone(s.report.DependencyPaths)
	cp.UnscannedPaths = slices.Clone(s.report.UnscannedPaths)
	return cp
}

// RenderedOutputs holds all egress-scrubbed PR Gate render surfaces.
type RenderedOutputs struct {
	Report      ScrubbedReport
	JSON        []byte
	Markdown    string
	SARIF       []byte
	Annotations []string
}

// ScrubMarkdown runs fail-closed egress scrubbing on rendered Markdown while
// preserving the sticky comment marker and GitHub's comment size cap.
func ScrubMarkdown(ctx context.Context, md string, s *redact.Scrubber) (string, error) {
	scrubbed, err := s.Scrub(ctx, md)
	if err != nil {
		return "", fmt.Errorf("scrub markdown: %w", err)
	}
	scrubbed = enforceCommentCap(scrubbed)
	if !strings.HasPrefix(scrubbed, StickyMarker+"\n") && scrubbed != StickyMarker {
		return "", errors.New("scrub markdown: sticky comment marker was lost after redaction")
	}
	return scrubbed, nil
}

// ScrubSARIF runs fail-closed egress scrubbing on a rendered SARIF 2.1.0 payload
// and verifies the scrubbed output remains valid JSON.
func ScrubSARIF(ctx context.Context, sarifBytes []byte, s *redact.Scrubber) ([]byte, error) {
	scrubbed, err := s.Scrub(ctx, string(sarifBytes))
	if err != nil {
		return nil, fmt.Errorf("scrub sarif: %w", err)
	}
	out := []byte(scrubbed)
	if !json.Valid(out) {
		return nil, errors.New("scrub sarif: redacted output is not valid JSON")
	}
	return out, nil
}

// ScrubJSON runs fail-closed egress scrubbing on a rendered JSON report and
// verifies the scrubbed output remains valid JSON.
func ScrubJSON(ctx context.Context, jsonBytes []byte, s *redact.Scrubber) ([]byte, error) {
	scrubbed, err := s.Scrub(ctx, string(jsonBytes))
	if err != nil {
		return nil, fmt.Errorf("scrub json: %w", err)
	}
	out := []byte(scrubbed)
	if !json.Valid(out) {
		return nil, errors.New("scrub json: redacted output is not valid JSON")
	}
	return out, nil
}

// ScrubAnnotations runs fail-closed egress scrubbing on each GitHub Actions
// workflow annotation line and verifies no line breaks were introduced.
func ScrubAnnotations(ctx context.Context, anns []string, s *redact.Scrubber) ([]string, error) {
	if len(anns) == 0 {
		return []string{}, nil
	}
	out := make([]string, len(anns))
	for i, a := range anns {
		scrubbed, err := s.Scrub(ctx, a)
		if err != nil {
			return nil, fmt.Errorf("scrub annotation %d: %w", i, err)
		}
		if strings.ContainsAny(scrubbed, "\r\n") {
			return nil, fmt.Errorf("scrub annotation %d: redacted annotation contains line break", i)
		}
		out[i] = scrubbed
	}
	return out, nil
}

// RenderScrubbed renders JSON, Markdown, SARIF, and GitHub workflow annotations
// and scrubs every output surface fail-closed through s (or the pure-Go
// fallback scrubber when s is nil).
func RenderScrubbed(ctx context.Context, r Report, s *redact.Scrubber) (RenderedOutputs, error) {
	jsonBytes, err := RenderJSON(r)
	if err != nil {
		return RenderedOutputs{}, fmt.Errorf("render json: %w", err)
	}
	md := RenderMarkdown(r)
	sarifBytes, err := RenderSARIF(r)
	if err != nil {
		return RenderedOutputs{}, fmt.Errorf("render sarif: %w", err)
	}
	anns := RenderAnnotations(r)

	scrubbedJSON, err := ScrubJSON(ctx, jsonBytes, s)
	if err != nil {
		return RenderedOutputs{}, err
	}
	var scrubbedReport Report
	if err := json.Unmarshal(scrubbedJSON, &scrubbedReport); err != nil {
		return RenderedOutputs{}, fmt.Errorf("unmarshal scrubbed json: %w", err)
	}
	scrubbedMD, err := ScrubMarkdown(ctx, md, s)
	if err != nil {
		return RenderedOutputs{}, err
	}
	scrubbedSARIF, err := ScrubSARIF(ctx, sarifBytes, s)
	if err != nil {
		return RenderedOutputs{}, err
	}
	scrubbedAnns, err := ScrubAnnotations(ctx, anns, s)
	if err != nil {
		return RenderedOutputs{}, err
	}

	return RenderedOutputs{
		Report:      ScrubbedReport{report: scrubbedReport},
		JSON:        scrubbedJSON,
		Markdown:    scrubbedMD,
		SARIF:       scrubbedSARIF,
		Annotations: scrubbedAnns,
	}, nil
}
