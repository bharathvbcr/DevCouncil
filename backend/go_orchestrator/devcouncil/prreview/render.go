package prreview

import (
	"context"
	"errors"
	"fmt"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/modelrouter"
)

// RenderWalkthrough builds the deterministic sticky walkthrough Markdown
// combining DevMap blast-radius context, persona summaries, and unanchored notes.
func RenderWalkthrough(outcome ReviewOutcome, blast *devmap.Blast) string {
	var b strings.Builder
	b.WriteString(StickyMarker)
	b.WriteString("\n### DevCouncil Multi-Persona PR Review\n\n")

	if blast != nil {
		b.WriteString("#### DevMap Blast-Radius Context\n\n")
		b.WriteString("| Signal | Count |\n| --- | ---: |\n")
		fmt.Fprintf(&b, "| Changed files | %d |\n", len(blast.ChangedFiles))
		fmt.Fprintf(&b, "| Changed symbols (seeds) | %d |\n", len(blast.Seeds))
		fmt.Fprintf(&b, "| Impacted callers | %d |\n", len(blast.Impacted))
		fmt.Fprintf(&b, "| Affected test files | %d |\n", len(blast.Tests))
		if len(blast.Tests) > 0 {
			b.WriteString("\n**Affected tests:** ")
			limit := min(len(blast.Tests), 10)
			tests := make([]string, 0, limit)
			for i := 0; i < limit; i++ {
				tests = append(tests, "`"+sanitizeInlineCode(blast.Tests[i].Path)+"`")
			}
			b.WriteString(strings.Join(tests, ", "))
			if len(blast.Tests) > limit {
				fmt.Fprintf(&b, " _(+%d more)_", len(blast.Tests)-limit)
			}
			b.WriteString("\n")
		}
		b.WriteString("\n")
	}

	if len(outcome.PersonaRuns) > 0 {
		runs := make([]PersonaResult, len(outcome.PersonaRuns))
		copy(runs, outcome.PersonaRuns)
		sort.Slice(runs, func(i, j int) bool { return runs[i].Persona < runs[j].Persona })

		b.WriteString("#### Reviewer Personas\n\n")
		b.WriteString("| Persona | Status | Model | Tier | Findings |\n| --- | --- | --- | --- | ---: |\n")
		for _, r := range runs {
			modelLabel := sanitizeInlineCode(r.Model)
			if modelLabel == "" {
				modelLabel = "-"
			}
			tierLabel := string(r.Tier)
			if tierLabel == "" {
				tierLabel = "-"
			}
			fmt.Fprintf(&b, "| `%s` | `%s` | `%s` | `%s` | %d |\n",
				r.Persona, r.Status, modelLabel, tierLabel, len(r.Suggestions))
		}
		b.WriteString("\n")

		for _, r := range runs {
			if strings.TrimSpace(r.Summary) == "" {
				continue
			}
			fmt.Fprintf(&b, "- **%s:** %s\n", r.Persona, strings.TrimSpace(r.Summary))
		}
		b.WriteString("\n")
	}

	if len(outcome.UnanchoredNotes) > 0 {
		b.WriteString("#### Additional Findings (Outside Diff Hunks)\n\n")
		for _, note := range outcome.UnanchoredNotes {
			loc := sanitizeInlineCode(note.Path)
			if note.Line > 0 {
				loc = fmt.Sprintf("%s:%d", loc, note.Line)
			}
			fmt.Fprintf(&b, "- **[%s / %s]** `%s` — **%s**: %s\n",
				note.Persona, note.Severity, loc, strings.TrimSpace(note.Title), strings.TrimSpace(note.Rationale))
		}
		b.WriteString("\n")
	}

	if outcome.Degraded && len(outcome.DegradedReasons) > 0 {
		b.WriteString("#### Review Notices\n\n")
		for _, reason := range outcome.DegradedReasons {
			fmt.Fprintf(&b, "- %s\n", strings.TrimSpace(reason))
		}
	}

	return enforceCommentCap(b.String())
}

// RenderSuggestionBody renders one GitHub inline Pull Request Review comment
// containing a persona header, rationale, and an optional GitHub `suggestion` block.
func RenderSuggestionBody(s InlineSuggestion) string {
	var b strings.Builder
	fmt.Fprintf(&b, "**[%s | %s] %s**\n\n%s",
		s.Persona, s.Severity, strings.TrimSpace(s.Title), strings.TrimSpace(s.Rationale))
	if strings.TrimSpace(s.SuggestedCode) != "" {
		code := strings.ReplaceAll(s.SuggestedCode, "```", "` ` `")
		b.WriteString("\n\n```suggestion\n")
		b.WriteString(strings.TrimRight(code, "\n"))
		b.WriteString("\n```")
	}
	return b.String()
}

// RenderReply formats an interactive slash-command reply comment.
func RenderReply(trigger modelrouter.TriggerKind, outcome ReviewOutcome) string {
	if strings.TrimSpace(outcome.Reply) != "" {
		return enforceCommentCap(fmt.Sprintf("### DevCouncil `%s` Response\n\n%s\n", trigger, strings.TrimSpace(outcome.Reply)))
	}
	return enforceCommentCap(outcome.Walkthrough)
}

// ScrubOutcome runs fail-closed egress scrubbing via redact.Scrubber across
// every LLM-generated surface: walkthrough, reply, persona summaries, inline
// suggestions, and unanchored notes. If scrubbing fails on any field, an error
// is returned and NO unscrubbed output is returned.
func ScrubOutcome(ctx context.Context, outcome ReviewOutcome, scrubber *redact.Scrubber) (ReviewOutcome, error) {
	scrub := func(label, text string) (string, error) {
		if text == "" {
			return "", nil
		}
		out, err := scrubber.Scrub(ctx, text)
		if err != nil {
			return "", fmt.Errorf("egress scrub failed for %s: %w", label, err)
		}
		return out, nil
	}

	var err error
	cleaned := outcome

	if cleaned.Walkthrough != "" {
		cleaned.Walkthrough, err = scrub("walkthrough", cleaned.Walkthrough)
		if err != nil {
			return ReviewOutcome{}, err
		}
		cleaned.Walkthrough = enforceCommentCap(cleaned.Walkthrough)
		if strings.HasPrefix(outcome.Walkthrough, StickyMarker) && !strings.HasPrefix(cleaned.Walkthrough, StickyMarker) {
			return ReviewOutcome{}, errors.New("egress scrub failed: sticky review marker lost after redaction")
		}
	}

	if cleaned.Reply != "" {
		cleaned.Reply, err = scrub("reply", cleaned.Reply)
		if err != nil {
			return ReviewOutcome{}, err
		}
		cleaned.Reply = enforceCommentCap(cleaned.Reply)
	}

	cleaned.Suggestions = make([]InlineSuggestion, len(outcome.Suggestions))
	for i, s := range outcome.Suggestions {
		sc := s
		if sc.Title, err = scrub(fmt.Sprintf("suggestion[%d].title", i), s.Title); err != nil {
			return ReviewOutcome{}, err
		}
		if sc.Rationale, err = scrub(fmt.Sprintf("suggestion[%d].rationale", i), s.Rationale); err != nil {
			return ReviewOutcome{}, err
		}
		if sc.SuggestedCode, err = scrub(fmt.Sprintf("suggestion[%d].suggested_code", i), s.SuggestedCode); err != nil {
			return ReviewOutcome{}, err
		}
		cleaned.Suggestions[i] = sc
	}

	cleaned.UnanchoredNotes = make([]InlineSuggestion, len(outcome.UnanchoredNotes))
	for i, s := range outcome.UnanchoredNotes {
		sc := s
		if sc.Title, err = scrub(fmt.Sprintf("unanchored[%d].title", i), s.Title); err != nil {
			return ReviewOutcome{}, err
		}
		if sc.Rationale, err = scrub(fmt.Sprintf("unanchored[%d].rationale", i), s.Rationale); err != nil {
			return ReviewOutcome{}, err
		}
		if sc.SuggestedCode, err = scrub(fmt.Sprintf("unanchored[%d].suggested_code", i), s.SuggestedCode); err != nil {
			return ReviewOutcome{}, err
		}
		cleaned.UnanchoredNotes[i] = sc
	}

	cleaned.PersonaRuns = make([]PersonaResult, len(outcome.PersonaRuns))
	for i, r := range outcome.PersonaRuns {
		rc := r
		if rc.Summary, err = scrub(fmt.Sprintf("persona[%d].summary", i), r.Summary); err != nil {
			return ReviewOutcome{}, err
		}
		cleaned.PersonaRuns[i] = rc
	}

	return cleaned, nil
}

func sanitizeInlineCode(s string) string {
	s = strings.ReplaceAll(s, "`", "'")
	s = strings.ReplaceAll(s, "\r", " ")
	s = strings.ReplaceAll(s, "\n", " ")
	return strings.TrimSpace(s)
}

func enforceCommentCap(s string) string {
	if len(s) <= MaxCommentBytes {
		return s
	}
	const footer = "\n\n_(Review output truncated to fit GitHub comment size limit.)_\n"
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
