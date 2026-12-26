package prgate

import "strings"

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
