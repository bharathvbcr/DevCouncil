package durablelog

import (
	"regexp"
	"strings"
	"sync"
)

const redacted = "[REDACTED]"

type redactRule struct {
	re   *regexp.Regexp
	repl string
	// keep, when set, is asked about each match first; true leaves it as is.
	keep func(match []string) bool
}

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

var redactRules = sync.OnceValue(func() []redactRule {
	return []redactRule{
		{re: regexp.MustCompile(`(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)`), repl: "[REDACTED:private-key]"},
		{re: regexp.MustCompile(`(?i)(authorization["']?\s*[:=]\s*["']?)(?:(?:bearer|basic|token)\s+)?[^\s"',;]+`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}`), repl: "${1} " + redacted},
		{re: regexp.MustCompile(`(?i)([a-z0-9_.-]*(?:password|passwd|pwd|secret|token|api[_-]?key|apikey|access[_-]?key|private[_-]?key|credentials?)[a-z0-9_.-]*["']?\s*[:=]\s*)(\[REDACTED[^\]]*\]|"[^"]*"|'[^']*'|[^\s"',;&})]+)`), repl: "${1}" + redacted, keep: isTokenCount},
		{re: regexp.MustCompile(`(://[^/\s:@]+:)[^@\s/]+@`), repl: "${1}" + redacted + "@"},
		{re: regexp.MustCompile(`\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}`), repl: redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:AKIA|ASIA|ABIA|ACCA)[A-Z0-9]{16,}`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:github_pat_[A-Za-z0-9_]{20,}|gh[pousr]_[A-Za-z0-9_]{20,})`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])sk-[A-Za-z0-9_-]{16,}`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:sk|rk)_(?:live|test|prod)_[A-Za-z0-9]{10,}`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])whsec_[A-Za-z0-9]{18,}`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:AIza[A-Za-z0-9_-]{26,}|GOCSPX-[A-Za-z0-9_-]{20,}|glpat-[A-Za-z0-9_-]{20,}|xox[bpoase]-[A-Za-z0-9-]{20,})`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:npm_[A-Za-z0-9]{30,}|hf_[A-Za-z0-9]{24,})`), repl: "${1}" + redacted},
	}
})

// Redact replaces secrets in s with [REDACTED] markers: PEM private keys,
// Authorization headers and bearer/basic credentials, key=value and "key":
// "value" pairs whose key names a password, secret, token, API key or
// credential, URL userinfo passwords, JWTs, and the token shapes of common
// providers (cloud, GitHub, GitLab, Slack, npm, Hugging Face, Stripe, Google,
// OpenAI/Anthropic-style sk- keys). It is deliberately over-eager: a record
// that merely mentions "token: expired" loses the word after the colon. A
// decimal value under a plural "tokens" key (input_tokens=1234) is a usage
// count and is kept. Input
// beyond 64 KiB is cut before scanning. Redact is idempotent.
func Redact(s string) string {
	if len(s) > maxRedactInput {
		s = s[:maxRedactInput] + "…[truncated]"
	}
	for _, r := range redactRules() {
		if r.keep == nil {
			s = r.re.ReplaceAllString(s, r.repl)
			continue
		}
		s = r.re.ReplaceAllStringFunc(s, func(m string) string {
			if sub := r.re.FindStringSubmatch(m); sub != nil && r.keep(sub) {
				return m
			}
			return r.re.ReplaceAllString(m, r.repl)
		})
	}
	return s
}
