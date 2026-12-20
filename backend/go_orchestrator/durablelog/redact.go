package durablelog

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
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
	// apply, when set, runs a custom pure-Go pass instead of re/repl.
	apply func(string) string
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

func isB64URLByte(b byte) bool {
	return (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9') || b == '-' || b == '_'
}

func isASCIIAlnum(b byte) bool {
	return (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9')
}

func isValidB64URLSegment(seg string) bool {
	if seg == "" {
		return false
	}
	trimmed := strings.TrimRight(seg, "=")
	if len(seg)-len(trimmed) > 2 || trimmed == "" {
		return false
	}
	for i := 0; i < len(trimmed); i++ {
		if !isB64URLByte(trimmed[i]) {
			return false
		}
	}
	return true
}

func decodeJSONObjectB64URL(seg string) ([]byte, bool) {
	if len(seg) < 8 || !isValidB64URLSegment(seg) {
		return nil, false
	}
	raw := strings.TrimRight(seg, "=")
	if len(raw)%4 == 1 {
		return nil, false
	}
	decoded, err := base64.RawURLEncoding.DecodeString(raw)
	if err != nil {
		return nil, false
	}
	trimmed := bytes.TrimSpace(decoded)
	if len(trimmed) < 2 || trimmed[0] != '{' || trimmed[len(trimmed)-1] != '}' {
		return nil, false
	}
	if !json.Valid(trimmed) {
		return nil, false
	}
	return trimmed, true
}

func findJWTHeaderStart(text string, segStart, segEnd int) (int, bool, bool) {
	seg := text[segStart:segEnd]
	if len(seg) < 8 {
		return 0, false, false
	}
	if segStart == 0 || !isASCIIAlnum(text[segStart-1]) {
		if decoded, ok := decodeJSONObjectB64URL(seg); ok {
			return segStart, bytes.Contains(decoded, []byte(`"enc"`)), true
		}
	}
	for i := 0; i < len(seg); i++ {
		if seg[i] == '_' && len(seg)-(i+1) >= 8 {
			if decoded, ok := decodeJSONObjectB64URL(seg[i+1:]); ok {
				return segStart + i + 1, bytes.Contains(decoded, []byte(`"enc"`)), true
			}
		}
	}
	return 0, false, false
}

func jwtRunEnd(text string, start int) int {
	end := start
	for end < len(text) {
		b := text[end]
		if isB64URLByte(b) || b == '.' {
			end++
		} else if b == '=' {
			eqEnd := end
			for eqEnd < len(text) && text[eqEnd] == '=' {
				eqEnd++
			}
			if eqEnd-end <= 2 && (eqEnd >= len(text) || !isB64URLByte(text[eqEnd])) {
				end = eqEnd
			} else {
				break
			}
		} else {
			break
		}
	}
	return end
}

func findJWTAndJWESpans(text string) [][2]int {
	var spans [][2]int
	at := 0
	for at < len(text) {
		if !isB64URLByte(text[at]) && text[at] != '.' {
			at++
			continue
		}
		end := jwtRunEnd(text, at)
		run := text[at:end]
		if strings.ContainsRune(run, '.') {
			var segs [][2]int
			segStart := at
			for i := at; i < end; i++ {
				if text[i] == '.' {
					segs = append(segs, [2]int{segStart, i})
					segStart = i + 1
				}
			}
			segs = append(segs, [2]int{segStart, end})
			for i := 0; i <= len(segs)-3; i++ {
				s0, e0 := segs[i][0], segs[i][1]
				if e0-s0 < 8 {
					continue
				}
				seg1 := text[segs[i+1][0]:segs[i+1][1]]
				seg2 := text[segs[i+2][0]:segs[i+2][1]]

				_, seg1JSON := decodeJSONObjectB64URL(seg1)
				jwtTail := seg1JSON && (seg2 == "" || (len(seg2) >= 10 && isValidB64URLSegment(seg2)))

				jweTail := false
				if i+4 < len(segs) {
					seg3 := text[segs[i+3][0]:segs[i+3][1]]
					seg4 := text[segs[i+4][0]:segs[i+4][1]]
					jweTail = (seg1 == "" || isValidB64URLSegment(seg1)) &&
						len(seg2) >= 10 && isValidB64URLSegment(seg2) &&
						len(seg3) > 0 && isValidB64URLSegment(seg3) &&
						len(seg4) >= 10 && isValidB64URLSegment(seg4)
				}
				if !jwtTail && !jweTail {
					continue
				}
				headerStart, hasEnc, ok := findJWTHeaderStart(text, s0, e0)
				if !ok {
					continue
				}
				if jweTail && (!jwtTail || hasEnc) {
					spans = append(spans, [2]int{headerStart, segs[i+4][1]})
					i += 4
				} else if jwtTail {
					spans = append(spans, [2]int{headerStart, segs[i+2][1]})
					i += 2
				}
			}
		}
		at = end
	}
	return spans
}

func scrubJWTAndJWE(text string) string {
	spans := findJWTAndJWESpans(text)
	if len(spans) == 0 {
		return text
	}
	var b strings.Builder
	b.Grow(len(text))
	last := 0
	for _, sp := range spans {
		if sp[0] < last {
			continue
		}
		b.WriteString(text[last:sp[0]])
		b.WriteString(redacted)
		last = sp[1]
	}
	b.WriteString(text[last:])
	return b.String()
}

// maxRedactInput bounds the text a redaction pass reads, so a pathological
// record cannot make the writer spend unbounded time in the regexes.
const maxRedactInput = 64 << 10

var redactRules = sync.OnceValue(func() []redactRule {
	return []redactRule{
		{re: regexp.MustCompile(`(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----|$)`), repl: "[REDACTED:private-key]"},
		{re: regexp.MustCompile(`(?is)-----BEGIN(?:…|\.\.\.) \(\d+ chars\).*?-----END [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----`), repl: "[REDACTED:private-key]"},
		{re: regexp.MustCompile(`(?i)-----END [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----`), repl: "[REDACTED:private-key]"},
		{apply: scrubJWTAndJWE},
		{re: regexp.MustCompile(`(?i)(authorization["']?\s*[:=]\s*["']?)(?:(?:bearer|basic|token|digest|negotiate|aws4-hmac-sha256)\s+)?[^\s"',;]+`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}`), repl: "${1} " + redacted},
		{re: regexp.MustCompile(`(?i)(["'](?:Set-)?Cookie["']\s*:\s*")((?:[^"\\\r\n]|\\.)+)(")`), repl: "${1}" + redacted + "${3}"},
		{re: regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_-])(?:Set-)?Cookie\s*:\s*)([^\r\n"'\\` + "`" + `]+)`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|client-secret|api-key|apikey|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)\s+)(["']?)([^\s"'` + "`" + `\\;,)\r\n-][^\s"'` + "`" + `\\;,)\r\n]*)`), repl: "${1}${2}" + redacted},
		{re: regexp.MustCompile(`(?i)([a-z0-9_.-]*(?:password|passwd|pwd|passphrase|secret|token|api[_-]?key|apikey|access[_-]?key|private[_-]?key|signing[_-]?key|encryption[_-]?key|master[_-]?key|jwt[_-]?key|oauth2[_-]?bearer|credentials?)[a-z0-9_.-]*["']?\s*[:=]\s*)(\[REDACTED[^\]]*\]|"[^"]*"|'[^']*'|[^\s"',;&})]+)`), repl: "${1}" + redacted, keep: isTokenCount},
		{re: regexp.MustCompile(`(://[^/\s:@]+:)[^@\s/]+@`), repl: "${1}" + redacted + "@"},
		{re: regexp.MustCompile(`(?i)(AccountKey\s*=\s*["']?)([A-Za-z0-9+/]{24,}={0,2})`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:AKIA|ASIA|ABIA|ACCA|A3T[A-Z0-9])[A-Z0-9]{16,}`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:github_pat_[A-Za-z0-9_]{20,}|gh[pousr]_[A-Za-z0-9_]{20,})`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])sk-[A-Za-z0-9_-]{16,}`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:sk|rk)_(?:live|test|prod)_[A-Za-z0-9]{10,}`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])whsec_[A-Za-z0-9]{18,}`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:AIza[A-Za-z0-9_-]{26,}|ya29\.[A-Za-z0-9_-][A-Za-z0-9._-]{18,}[A-Za-z0-9_-]|GOCSPX-[A-Za-z0-9_-]{20,}|glpat-[A-Za-z0-9_-]{20,}|xox[bpoase]-[A-Za-z0-9-]{20,})`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{30,}|pypi-[A-Za-z0-9_-]{24,}|hf_[A-Za-z0-9]{24,})`), repl: "${1}" + redacted},
		{re: regexp.MustCompile(`(^|[^A-Za-z0-9])(?:do[por]_v1_[A-Za-z0-9]{20,}|lin_(?:api|oauth)_[A-Za-z0-9]{20,}|gsk_[A-Za-z0-9]{24,}|hv[sbr]\.[A-Za-z0-9_-]{20,})`), repl: "${1}" + redacted},
	}
})

// Redact replaces secrets in s with [REDACTED] markers: PEM private keys,
// Authorization and Cookie/Set-Cookie headers, bearer/basic credentials,
// key=value and "key": "value" pairs and CLI flags whose key names a password,
// secret, token, API key or credential, URL userinfo passwords, Azure
// AccountKey strings, JWTs (including alg:none and whitespace-padded headers)
// and 5-part JWEs, and the token shapes of common providers (AWS, GitHub,
// GitLab, Slack, SendGrid, npm, PyPI, DigitalOcean, Linear, Groq, Vault,
// Hugging Face, Stripe, Google, OpenAI/Anthropic-style sk- keys). It is
// deliberately over-eager: a record that merely mentions "token: expired" loses
// the word after the colon. A decimal value under a plural "tokens" key
// (input_tokens=1234) is a usage count and is kept. Input beyond 64 KiB is cut
// before scanning. Redact is idempotent.
func Redact(s string) string {
	if len(s) > maxRedactInput {
		s = s[:maxRedactInput] + "…[truncated]"
	}
	for _, r := range redactRules() {
		if r.apply != nil {
			s = r.apply(s)
			continue
		}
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
