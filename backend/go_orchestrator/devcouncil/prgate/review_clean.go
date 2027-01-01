package prgate

import (
	"log/slog"
	"strings"
	"unicode"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
)

const (
	// maxReviewCleanRounds bounds how often text is looked at again after a
	// change. Ordinary text settles in two rounds; more means that something was
	// hidden inside something hidden.
	maxReviewCleanRounds = 8

	// WithheldReviewText stands in for text that did not settle.
	WithheldReviewText = "_(This text was withheld: it could not be made safe to post.)_"
)

// UncoverReviewMarkdown scrubs text together with everything that sanitizing
// would bring to light, such as a token with an HTML comment in the middle. It
// has to come before SanitizeReviewMarkdown, which can uncover a secret and
// split it in one step, for example at the "@" of a connection string, so that
// no later scrub recognizes it. The result is not sanitized yet.
func UncoverReviewMarkdown(text string, scrub func(string) (string, error)) (string, error) {
	scrubbed := false
	for range maxReviewCleanRounds {
		open := uncoverReviewMarkdown(text)
		if scrubbed && open == text {
			return text, nil
		}
		var err error
		if text, err = scrub(open); err != nil {
			return "", err
		}
		scrubbed = true
	}
	return WithheldReviewText, nil
}

// CleanReviewMarkdown returns text that is both sanitized and scrubbed. One of
// each is not enough: a redaction can take away the character that kept an "@"
// from being a mention, or the line that opened a code block. So the two repeat
// until neither changes anything.
//
// It must not be given text with our own hidden markers or images, which it
// would remove.
func CleanReviewMarkdown(text string, scrub func(string) (string, error)) (string, error) {
	if strings.TrimSpace(text) == "" {
		return "", nil
	}
	for range maxReviewCleanRounds {
		open, err := UncoverReviewMarkdown(text, scrub)
		if err != nil {
			return "", err
		}
		safe := SanitizeReviewMarkdown(open)
		if safe == open {
			return safe, nil
		}
		if text, err = scrub(safe); err != nil {
			return "", err
		}
		if text == safe {
			return safe, nil
		}
	}
	return WithheldReviewText, nil
}

// patchCode is a suggested patch with \n line ends and none at the end. It is
// code, not Markdown, so everything else stays, indentation above all.
func patchCode(raw string) string {
	code := strings.ReplaceAll(strings.ReplaceAll(raw, "\r\n", "\n"), "\r", "\n")
	return strings.TrimRight(code, "\n")
}

// patchProblem says why a patch cannot be shown, or returns "".
func patchProblem(patch string) string {
	switch {
	case strings.TrimSpace(patch) == "":
		return "it is blank"
	case len(patch) > maxInlineSuggestionBytes:
		return "it is too long"
	case strings.ContainsFunc(patch, isHiddenRune):
		return "it has invisible characters"
	case containsReviewRedactionMarker(patch), redact.ContainsFallbackSecret(patch):
		return "it has a secret or a redaction"
	}
	return ""
}

// isHiddenRune reports whether r can make code read differently from what it is.
func isHiddenRune(r rune) bool {
	return r != '\n' && r != '\t' && unicode.In(r, unicode.Cc, unicode.Cf, unicode.Zl, unicode.Zp,
		unicode.Other_Default_Ignorable_Code_Point, unicode.Variation_Selector)
}

// CleanSuggestedPatch returns the patch as it can be shown, or "" and why it
// was dropped. A patch is never changed to make it safe, because then it is no
// longer the code that was suggested.
func CleanSuggestedPatch(raw string, scrub func(string) (string, error)) (patch, dropped string, err error) {
	return cleanSuggestedPatch(raw, scrub)
}

// cleanSuggestedPatch returns the patch as it can be shown, or "" and why it was
// dropped. A patch is never changed to make it safe, because then it is no longer
// the code that was suggested.
func cleanSuggestedPatch(raw string, scrub func(string) (string, error)) (patch, dropped string, err error) {
	if raw == "" {
		return "", "", nil
	}
	patch = patchCode(raw)
	if problem := patchProblem(patch); problem != "" {
		return "", problem, nil
	}
	found := false
	watch := func(text string) (string, error) {
		out, err := scrub(text)
		found = found || out != text
		return out, err
	}
	if _, err := watch(patch); err != nil {
		return "", "", err
	}
	// Then look for a token covered by Markdown or by a comment, which inside a
	// fence only the second form takes out. These forms are not what is shown, so
	// it does not matter that they differ from the patch.
	forms := []string{patch}
	if strings.Contains(patch, "<!--") {
		forms = append(forms, removeHTMLComments(patch, false))
	}
	for _, form := range forms {
		open, err := UncoverReviewMarkdown(form, watch)
		if err != nil {
			return "", "", err
		}
		if found || open == WithheldReviewText {
			return "", "it has a secret, or text that did not settle", nil
		}
	}
	return patch, "", nil
}

// logDroppedPatch leaves a trace of a patch that is missing from its comment. It
// must not repeat any of the patch.
func logDroppedPatch(path string, line int, why string) {
	if redact.ContainsFallbackSecret(path) {
		path = "(withheld)"
	}
	slog.Warn("devcouncil pr-gate: suggested patch dropped", "path", path, "line", line, "reason", why)
}
