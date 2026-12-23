package durablelog

import (
	"regexp"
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
	// authHeader matches an Authorization key and the first word of its value;
	// authNext the word after it.
	authHeader *regexp.Regexp
	authNext   *regexp.Regexp
	// bareAuth matches "Bearer x" and "Basic x" with no Authorization key.
	bareAuth *regexp.Regexp
	skKey    *regexp.Regexp
}

var getLogRules = sync.OnceValue(func() *logRules {
	const word = "[^\\s\"'`,;&)}\\]\\\\]"
	return &logRules{
		openPrivateKey: regexp.MustCompile(`(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----|$)`),
		authHeader:     regexp.MustCompile(`(?i)authorization(?:\\*["'])?[ \t]*(?::=|:|=)[ \t]*\[*(?:\\*["'])?(` + word + `+)`),
		authNext:       regexp.MustCompile(`^[ \t]+(` + word + `+)`),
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

// redactAuthorization replaces what follows an Authorization key: the word
// after a scheme secretredact knows, or a value with no scheme, or an unknown
// scheme together with its credential. As with password=, the key alone is
// enough: "authorization: x" loses its x whatever x is.
func redactAuthorization(s string, rules *logRules) string {
	var b strings.Builder
	last := 0
	for pos := 0; ; {
		loc := rules.authHeader.FindStringSubmatchIndex(s[pos:])
		if loc == nil {
			break
		}
		start, end := pos+loc[2], pos+loc[3]
		pos = end
		first := s[start:end]
		if strings.HasPrefix(first, "[REDACTED") || strings.HasPrefix(first, "REDACTED") && s[start-1] == '[' {
			continue
		}
		next := rules.authNext.FindStringSubmatchIndex(s[end:])
		if isAuthScheme(first) {
			if next == nil || strings.HasPrefix(s[end+next[2]:], "[REDACTED") {
				continue
			}
			start, end = end+next[2], end+next[3]
		} else if next != nil && !strings.HasPrefix(s[end+next[2]:], "[REDACTED") && looksLikeCredential(s[end+next[2]:end+next[3]]) {
			end += next[3]
		}
		// A word stops before "]", so one that holds a marker lacks its bracket.
		if strings.Contains(s[start:end], "[REDACTED") && end < len(s) && s[end] == ']' {
			end++
		}
		b.WriteString(s[last:start])
		b.WriteString(markerAuth)
		last, pos = end, end
	}
	if last == 0 {
		return s
	}
	b.WriteString(s[last:])
	return b.String()
}

// redactBareAuth needs a digit in the token so that prose such as "basic
// authentication is disabled" survives.
func redactBareAuth(s string, rules *logRules) string {
	return rules.bareAuth.ReplaceAllStringFunc(s, func(m string) string {
		sub := rules.bareAuth.FindStringSubmatch(m)
		if !hasDigit(sub[2]) {
			return m
		}
		return sub[1] + markerAuth
	})
}

// redactSKKeys covers sk- keys of any vendor. Lowercase words joined by dashes
// ("sk-learn-contrib-packages") are a name, not a key.
func redactSKKeys(s string, rules *logRules) string {
	return rules.skKey.ReplaceAllStringFunc(s, func(m string) string {
		sub := rules.skKey.FindStringSubmatch(m)
		if strings.ContainsAny(sub[2], "-_") && !hasDigit(sub[2]) && sub[2] == strings.ToLower(sub[2]) {
			return m
		}
		return sub[1] + markerSKKey
	})
}

// Redact replaces secrets in s with inert [REDACTED] markers by delegating
// vendor tokens, PEM private keys, JWT/JWE tokens, Authorization and Cookie
// headers, CLI secret flags, URL credentials, and Azure AccountKey strings to
// secretredact.Scrub, followed by a token-count-aware generic key-value pass.
// Log-only rules add what the shared scrubber is too strict for: a PEM private
// key with no footer (the rest of the text is dropped), an Authorization value
// with an unknown scheme or none, "Bearer x" and "Basic x" on their own when x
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
	scrubbed = redactAuthorization(scrubbed, rules)
	scrubbed = redactBareAuth(scrubbed, rules)
	scrubbed = redactSKKeys(scrubbed, rules)
	re := genericKVRule()
	return re.ReplaceAllStringFunc(scrubbed, func(m string) string {
		if sub := re.FindStringSubmatch(m); sub != nil && isTokenCount(sub) {
			return m
		}
		return re.ReplaceAllString(m, "${1}"+redacted)
	})
}
