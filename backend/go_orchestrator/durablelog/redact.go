package durablelog

import "regexp"

const redacted = "[REDACTED]"

type redactRule struct {
	re   *regexp.Regexp
	repl string
}

// maxRedactInput bounds the text a redaction pass reads, so a pathological
// record cannot make the writer spend unbounded time in the regexes.
const maxRedactInput = 64 << 10

var redactRules = []redactRule{
	{regexp.MustCompile(`(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)`), "[REDACTED:private-key]"},
	{regexp.MustCompile(`(?i)(authorization["']?\s*[:=]\s*["']?)(?:(?:bearer|basic|token)\s+)?[^\s"',;]+`), "${1}" + redacted},
	{regexp.MustCompile(`(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}`), "${1} " + redacted},
	{regexp.MustCompile(`(?i)([a-z0-9_.-]*(?:password|passwd|pwd|secret|token|api[_-]?key|apikey|access[_-]?key|private[_-]?key|credentials?)[a-z0-9_.-]*["']?\s*[:=]\s*)(?:\[REDACTED[^\]]*\]|"[^"]*"|'[^']*'|[^\s"',;&})]+)`), "${1}" + redacted},
	{regexp.MustCompile(`(://[^/\s:@]+:)[^@\s/]+@`), "${1}" + redacted + "@"},
	{regexp.MustCompile(`\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}`), redacted},
	{regexp.MustCompile(`(^|[^A-Za-z0-9])(?:AKIA|ASIA|ABIA|ACCA)[A-Z0-9]{16,}`), "${1}" + redacted},
	{regexp.MustCompile(`(^|[^A-Za-z0-9])(?:github_pat_[A-Za-z0-9_]{20,}|gh[pousr]_[A-Za-z0-9_]{20,})`), "${1}" + redacted},
	{regexp.MustCompile(`(^|[^A-Za-z0-9])sk-[A-Za-z0-9_-]{16,}`), "${1}" + redacted},
	{regexp.MustCompile(`(^|[^A-Za-z0-9])(?:sk|rk)_(?:live|test|prod)_[A-Za-z0-9]{10,}`), "${1}" + redacted},
	{regexp.MustCompile(`(^|[^A-Za-z0-9])whsec_[A-Za-z0-9]{18,}`), "${1}" + redacted},
	{regexp.MustCompile(`(^|[^A-Za-z0-9])(?:AIza[A-Za-z0-9_-]{26,}|GOCSPX-[A-Za-z0-9_-]{20,}|glpat-[A-Za-z0-9_-]{20,}|xox[bpoase]-[A-Za-z0-9-]{20,})`), "${1}" + redacted},
	{regexp.MustCompile(`(^|[^A-Za-z0-9])(?:npm_[A-Za-z0-9]{30,}|hf_[A-Za-z0-9]{24,})`), "${1}" + redacted},
}

// Redact replaces secrets in s with [REDACTED] markers: PEM private keys,
// Authorization headers and bearer/basic credentials, key=value and "key":
// "value" pairs whose key names a password, secret, token, API key or
// credential, URL userinfo passwords, JWTs, and the token shapes of common
// providers (cloud, GitHub, GitLab, Slack, npm, Hugging Face, Stripe, Google,
// OpenAI/Anthropic-style sk- keys). It is deliberately over-eager: a record
// that merely mentions "token: expired" loses the word after the colon. Input
// beyond 64 KiB is cut before scanning. Redact is idempotent.
func Redact(s string) string {
	if len(s) > maxRedactInput {
		s = s[:maxRedactInput] + "…[truncated]"
	}
	for _, r := range redactRules {
		s = r.re.ReplaceAllString(s, r.repl)
	}
	return s
}
