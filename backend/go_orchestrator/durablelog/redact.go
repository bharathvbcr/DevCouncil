package durablelog

import (
	"cmp"
	"regexp"
	"slices"
	"strings"
	"sync"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/secretredact"
)

const redacted = "[REDACTED]"

// scrubSecrets is the shared pure-Go scrubber, replaceable in tests to verify
// fail-closed handling on non-convergence.
var scrubSecrets = secretredact.Scrub

// isTokenCount reports whether a keyed match is a token count rather than a
// credential: a plural "tokens" key (input_tokens, max_tokens, total_tokens)
// with a purely decimal value. Usage lines are what a reader of an agent
// host's log most needs, and a count is never a secret. A singular "token"
// key keeps being redacted even when numeric: that can be a one-time code.
func isTokenCount(match []string) bool {
	key := strings.ToLower(match[1])
	if !strings.Contains(key, "tokens") {
		return false
	}
	value := strings.Trim(match[2], `"'`)
	if value == "" {
		return false
	}
	for _, r := range value {
		if r < '0' || r > '9' {
			return false
		}
	}
	return true
}

// maxRedactInput bounds the text a redaction pass reads, so a pathological
// record cannot make the writer spend unbounded time in the regexes.
const maxRedactInput = 64 << 10

var genericKVRule = sync.OnceValue(func() *regexp.Regexp {
	return regexp.MustCompile(`(?i)([a-z0-9_.-]*(?:password|passwd|pwd|secret|token|api[_-]?key|apikey|access[_-]?key|private[_-]?key|credentials?)[a-z0-9_.-]*["']?\s*[:=]\s*)(\[REDACTED[^\]]*\]|"[^"]*"|'[^']*'|[^\s"',;&})]+)`)
})

// Markers the log-only rules write; the same ones secretredact uses for the
// same families.
const (
	markerPrivateKey = "[REDACTED:private-key]"
	markerAuth       = "[REDACTED:auth-header]"
	markerSKKey      = "[REDACTED:sk-key]"
)

// logRules are broader than secretredact's high-confidence rules, which are
// shared with egress scrubbing. A log line stays on disk for days, so here a
// lost word costs less than a stored credential.
type logRules struct {
	// openPrivateKey matches from a PEM header to its footer, or to the end of
	// the text when the footer is missing (a cut or partial key).
	openPrivateKey *regexp.Regexp
	// authHeader matches an Authorization key and the start of its value: a
	// parameter list or one word. authNext matches the same after a space, and
	// authMember the value of a "key:" word. authQuoted is a quoted parameter value.
	authHeader *regexp.Regexp
	authNext   *regexp.Regexp
	authMember *regexp.Regexp
	authQuoted *regexp.Regexp
	// bareAuth matches "Bearer x" and "Basic x" with no Authorization key.
	bareAuth *regexp.Regexp
	skKey    *regexp.Regexp
}

var getLogRules = sync.OnceValue(func() *logRules {
	const word = "[^\\s\"'`,;&)}\\]\\\\]"
	return &logRules{
		openPrivateKey: regexp.MustCompile(`(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----|$)`),
		authHeader:     regexp.MustCompile(`(?i)authorization(?:\\*["'])?[ \t]*(?::=|:|=)[ \t]*\[*(?:\\*["'])?(` + secretredact.AuthParams + `|` + word + `+)`),
		authNext:       regexp.MustCompile(`^[ \t]+(` + secretredact.AuthParams + `|` + word + `+)`),
		authMember:     regexp.MustCompile(`^[ \t]*(` + secretredact.AuthQuoted + `|` + word + `+)`),
		authQuoted:     regexp.MustCompile(secretredact.AuthQuoted),
		bareAuth:       regexp.MustCompile(`(?i)\b((?:bearer|basic)\s+)([A-Za-z0-9._~+/=-]{16,})`),
		skKey:          regexp.MustCompile(`(^|[^A-Za-z0-9])sk-([A-Za-z0-9_-]{16,})`),
	}
})

func isAuthScheme(word string) bool {
	switch strings.ToLower(word) {
	case "bearer", "basic", "token", "digest", "negotiate", "aws4-hmac-sha256":
		return true
	}
	return false
}

func hasDigit(s string) bool { return strings.ContainsAny(s, "0123456789") }

// looksLikeCredential decides whether the word after an unknown Authorization
// scheme belongs to the value: long, or medium with a digit. A key=value word
// is the record's next attribute, not a token.
func looksLikeCredential(word string) bool {
	if strings.Contains(strings.TrimRight(word, "="), "=") || strings.Contains(word, "://") {
		return false
	}
	return len(word) >= 16 || len(word) >= 8 && hasDigit(word)
}

// isParameterOf decides whether next, the text after an unknown Authorization
// scheme, holds that scheme's parameters: a comma-separated list, or a quoted
// one after a word that reads as a scheme name.
func isParameterOf(scheme, next string, rules *logRules) bool {
	if strings.Contains(rules.authQuoted.ReplaceAllString(next, ""), ",") {
		return true
	}
	return strings.ContainsAny(next, "\"'") && !hasDigit(scheme)
}

// span is one range of a text to replace with marker.
type span struct {
	start, end int
	marker     string
}

// maxAuthObject bounds the search for the end of an object value.
const maxAuthObject = 4 << 10

// authObjectSpan covers what is inside the object that opens at s[open]. An
// object that does not end within maxAuthObject counts to the end of its line.
func authObjectSpan(s string, open int) span {
	rest := s[open+1:]
	if len(rest) > maxAuthObject {
		rest = rest[:maxAuthObject]
	}
	depth := 1
	// The quote that is open, and the number of backslashes before it: inside
	// an escaped string, \" ends what \" started.
	var quote byte
	quoteSlashes, slashes := 0, 0
	for i := 0; i < len(rest); i++ {
		c := rest[i]
		if c == '\\' {
			slashes++
			continue
		}
		switch {
		case quote != 0:
			if c == quote && slashes == quoteSlashes {
				quote = 0
			}
		case c == '"' || c == '\'':
			quote, quoteSlashes = c, slashes
		case c == '{':
			depth++
		case c == '}':
			depth--
			if depth == 0 {
				return span{open + 1, open + 1 + i, markerAuth}
			}
		}
		slashes = 0
	}
	end := len(s)
	if i := strings.IndexAny(s[open:], "\r\n"); i >= 0 {
		end = open + i
	}
	return span{open + 1, end, markerAuth}
}

// authorizationSpans finds what follows an Authorization key: the word or
// parameters after a scheme secretredact knows, or a value with no scheme, or
// an unknown scheme together with its credential, or the members of an object.
// As with password=, the key alone is enough: "authorization: x" loses its x
// whatever x is.
func authorizationSpans(s string, rules *logRules) []span {
	var spans []span
	for pos := 0; ; {
		loc := rules.authHeader.FindStringSubmatchIndex(s[pos:])
		if loc == nil {
			return spans
		}
		start, end := pos+loc[2], pos+loc[3]
		pos = end
		first := s[start:end]
		if strings.HasPrefix(first, "[REDACTED") || strings.HasPrefix(first, "REDACTED") && s[start-1] == '[' {
			continue
		}
		if first[0] == '{' {
			sp := authObjectSpan(s, start)
			if inner := s[sp.start:sp.end]; strings.TrimSpace(inner) != "" && !strings.HasPrefix(inner, markerAuth) {
				spans = append(spans, sp)
			}
			pos = max(pos, sp.end)
			continue
		}
		next := rules.authNext.FindStringSubmatchIndex(s[end:])
		if next != nil && strings.HasPrefix(s[end+next[2]:], "[REDACTED") {
			next = nil
		}
		switch {
		case isAuthScheme(first):
			if next == nil {
				continue
			}
			start, end = end+next[2], end+next[3]
		case strings.HasSuffix(first, ":"):
			// The word is a key too, so the value is what follows it.
			if m := rules.authMember.FindStringSubmatchIndex(s[end:]); m != nil && !strings.HasPrefix(s[end+m[2]:], "[REDACTED") {
				end += m[3]
			}
		case next != nil:
			if word := s[end+next[2] : end+next[3]]; looksLikeCredential(word) || isParameterOf(first, word, rules) {
				end += next[3]
			}
		}
		// A word stops before "]", so one that holds a marker lacks its bracket.
		if i := strings.LastIndex(s[start:end], "[REDACTED"); i >= 0 && !strings.Contains(s[start+i:end], "]") && end < len(s) && s[end] == ']' {
			end++
		}
		spans = append(spans, span{start, end, markerAuth})
		pos = end
	}
}

// bareAuthSpans needs a digit in the token so that prose such as "basic
// authentication is disabled" survives.
func bareAuthSpans(s string, rules *logRules) []span {
	var spans []span
	for _, m := range rules.bareAuth.FindAllStringSubmatchIndex(s, -1) {
		if hasDigit(s[m[4]:m[5]]) {
			spans = append(spans, span{m[4], m[5], markerAuth})
		}
	}
	return spans
}

// skKeySpans covers sk- keys of any vendor. Lowercase words joined by dashes
// ("sk-learn-contrib-packages") are a name, not a key.
func skKeySpans(s string, rules *logRules) []span {
	var spans []span
	for _, m := range rules.skKey.FindAllStringSubmatchIndex(s, -1) {
		word := s[m[4]:m[5]]
		if strings.ContainsAny(word, "-_") && !hasDigit(word) && word == strings.ToLower(word) {
			continue
		}
		spans = append(spans, span{m[3], m[1], markerSKKey})
	}
	return spans
}

// keyValueSpans covers the values of keys that name a secret.
func keyValueSpans(s string) []span {
	var spans []span
	for _, m := range genericKVRule().FindAllStringSubmatchIndex(s, -1) {
		if !isTokenCount([]string{s[m[0]:m[1]], s[m[2]:m[3]], s[m[4]:m[5]]}) {
			spans = append(spans, span{m[4], m[5], redacted})
		}
	}
	return spans
}

// replaceSpans replaces the union of spans. Of spans that overlap, the marker
// of the one that starts first is written; at the same start, the one listed
// first.
func replaceSpans(s string, spans []span) string {
	if len(spans) == 0 {
		return s
	}
	slices.SortStableFunc(spans, func(a, b span) int { return cmp.Compare(a.start, b.start) })
	var b strings.Builder
	last := 0
	for i := 0; i < len(spans); {
		cur := spans[i]
		for i++; i < len(spans) && spans[i].start < cur.end; i++ {
			cur.end = max(cur.end, spans[i].end)
		}
		b.WriteString(s[last:cur.start])
		b.WriteString(cur.marker)
		last = cur.end
	}
	b.WriteString(s[last:])
	return b.String()
}

// Redact replaces secrets in s with inert [REDACTED] markers by delegating
// vendor tokens, PEM private keys, JWT/JWE tokens, Authorization and Cookie
// headers, CLI secret flags, URL credentials, and Azure AccountKey strings to
// secretredact.Scrub, followed by a token-count-aware generic key-value rule.
// Log-only rules add what the shared scrubber is too strict for: a PEM private
// key with no footer (the rest of the text is dropped), an Authorization value
// with an unknown scheme, none, or an object, "Bearer x" and "Basic x" on their own when x
// has at least 16 characters and a digit, and sk- keys from 16 characters.
// A decimal value under a plural "tokens" key (input_tokens=1234) is a usage
// count and is kept. Input beyond 64 KiB is cut before scanning. If the shared
// scrubber reports non-convergence, Redact fails closed by returning an inert
// redaction placeholder. Redact is idempotent.
func Redact(s string) string {
	if len(s) > maxRedactInput {
		s = s[:maxRedactInput] + "…[truncated]"
	}
	rules := getLogRules()
	// Before Scrub, which replaces a lone PEM header and so would leave the
	// key's body with nothing to recognise it by.
	s = rules.openPrivateKey.ReplaceAllString(s, markerPrivateKey)
	scrubbed, err := scrubSecrets(s)
	if err != nil {
		return redacted
	}
	// Every rule reads the same text. Run in turn, one rule's marker could take
	// the key that another needs to find its value.
	spans := keyValueSpans(scrubbed)
	spans = append(spans, authorizationSpans(scrubbed, rules)...)
	spans = append(spans, bareAuthSpans(scrubbed, rules)...)
	spans = append(spans, skKeySpans(scrubbed, rules)...)
	return replaceSpans(scrubbed, spans)
}
