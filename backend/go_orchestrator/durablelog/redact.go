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

// Redact replaces secrets in s with inert [REDACTED] markers by delegating
// vendor tokens, PEM private keys, JWT/JWE tokens, Authorization and Cookie
// headers, CLI secret flags, URL credentials, and Azure AccountKey strings to
// secretredact.Scrub, followed by a token-count-aware generic key-value pass.
// A decimal value under a plural "tokens" key (input_tokens=1234) is a usage
// count and is kept. Input beyond 64 KiB is cut before scanning. If the shared
// scrubber reports non-convergence, Redact fails closed by returning an inert
// redaction placeholder. Redact is idempotent.
func Redact(s string) string {
	if len(s) > maxRedactInput {
		s = s[:maxRedactInput] + "…[truncated]"
	}
	scrubbed, err := scrubSecrets(s)
	if err != nil {
		return redacted
	}
	re := genericKVRule()
	return re.ReplaceAllStringFunc(scrubbed, func(m string) string {
		if sub := re.FindStringSubmatch(m); sub != nil && isTokenCount(sub) {
			return m
		}
		return re.ReplaceAllString(m, "${1}"+redacted)
	})
}
