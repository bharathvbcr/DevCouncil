// Package secretredact provides a stdlib-only pure-Go secret scrubber shared
// by durablelog and devcouncil/dc/redact.
//
// All regex compilation is deferred via sync.OnceValue so importing this
// package incurs minimal startup cost. Scrubbing runs a bounded convergence
// loop and fails closed if any secret pattern still matches afterward.
package secretredact

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"regexp"
	"strings"
	"sync"
)

type rule struct {
	name        string
	re          *regexp.Regexp
	replacement string
	contains    func(string) bool
	apply       func(string) string
}

// rules holds high-confidence secret token and contextual secret patterns for
// pure-Go defense-in-depth scrubbing. Patterns are ordered longest/most-specific
// prefix first, followed by JWT/JWE decoding and contextual rules, and use
// non-alphanumeric leading boundaries (not `\b`, because `_` is a word char in
// regex and must still separate tokens in filenames or identifiers).
// Replacements are inert markers that never re-trigger any rule or break
// JSON/Markdown/SARIF structure.
var rules = sync.OnceValue(func() []rule {
	urlCredsRe := regexp.MustCompile(`([a-zA-Z][a-zA-Z0-9+.-]{1,20}://[^/\s:@"'` + "`" + `]+:)([^/\s@"'` + "`" + `<>]+)(@)`)
	authHeaderRe := regexp.MustCompile(`(?i)((?:["']?Authorization["']?\s*[:=]\s*["']?)(?:Bearer|Basic|Token|Digest|Negotiate|AWS4-HMAC-SHA256)\s+)([^\s"',;\r\n\\` + "`" + `]+)`)
	cookieJSONRe := regexp.MustCompile(`(?i)(["'](?:Set-)?Cookie["']\s*:\s*")((?:[^"\\\r\n]|\\.)+)(")`)
	cookieInlineRe := regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_-])(?:Set-)?Cookie\s*:\s*)([^\r\n"'\\` + "`" + `]+)`)
	cliFlagQuotedRe := regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|secret|client-secret|api-key|apikey|token|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)=["'])([^"'\r\n\\]+)(["'])`)
	cliFlagUnquotedRe := regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|secret|client-secret|api-key|apikey|token|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)=)([^\s"'` + "`" + `\\;,)\r\n]+)`)
	cliFlagSpacedRe := regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|client-secret|api-key|apikey|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)\s+)(["']?)([^\s"'` + "`" + `\\;,)\r\n-][^\s"'` + "`" + `\\;,)\r\n]*)`)
	assignQuotedRe := regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_])["']?(?:[A-Za-z0-9_.-]*[_-])?(?:password|passwd|passphrase|client_secret|api_key|apikey|access_token|refresh_token|auth_token|oauth_token|secret_key|signing_key|encryption_key|master_key|jwt_key|private_key)["']?\s*[:=]\s*["'])([^"'\r\n\\]+)(["'])`)
	assignUnquotedRe := regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_])(?:[A-Za-z0-9_.-]*[_-])?(?:password|passwd|passphrase|client_secret|api_key|apikey|access_token|refresh_token|auth_token|oauth_token|secret_key|signing_key|encryption_key|master_key|jwt_key|private_key)\s*[:=]\s*)([^\s"'` + "`" + `\\;,)\r\n}]+)`)

	return []rule{
		{
			name:        "pem_private_key_block",
			re:          regexp.MustCompile(`(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----.*?-----END [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----`),
			replacement: "[REDACTED:private-key]",
		},
		{
			name:        "pem_private_key_partial_block",
			re:          regexp.MustCompile(`(?is)-----BEGIN(?:…|\.\.\.) \(\d+ chars\).*?-----END [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----`),
			replacement: "[REDACTED:private-key]",
		},
		{
			name:        "pem_private_key_header",
			re:          regexp.MustCompile(`(?i)-----BEGIN [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----`),
			replacement: "[REDACTED:private-key]",
		},
		{
			name:        "pem_private_key_footer",
			re:          regexp.MustCompile(`(?i)-----END [A-Z0-9 ]*PRIVATE KEY[A-Z0-9 ]*-----`),
			replacement: "[REDACTED:private-key]",
		},
		{
			name:        "aws_access_key_id",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])(?:AKIA|ASIA|ABIA|ACCA|A3T[A-Z0-9])[A-Z0-9]{16,}`),
			replacement: "${1}[REDACTED:aws-key]",
		},
		{
			name:        "github_pat",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])github_pat_[A-Za-z0-9_]{20,}`),
			replacement: "${1}[REDACTED:github-pat]",
		},
		{
			name:        "github_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])gh[pousr]_[A-Za-z0-9_]{20,}`),
			replacement: "${1}[REDACTED:github-token]",
		},
		{
			name:        "anthropic_api_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])sk-ant-[A-Za-z0-9_-]{16,}`),
			replacement: "${1}[REDACTED:anthropic-key]",
		},
		{
			name:        "openai_scoped_api_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])sk-(?:proj|admin|svcacct)-[A-Za-z0-9_-]{16,}`),
			replacement: "${1}[REDACTED:openai-key]",
		},
		{
			name:        "openrouter_api_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])sk-or-v1-[A-Za-z0-9_-]{24,}`),
			replacement: "${1}[REDACTED:openrouter-key]",
		},
		{
			name:        "openai_api_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])sk-[A-Za-z0-9]{20,}`),
			replacement: "${1}[REDACTED:sk-key]",
		},
		{
			name:        "stripe_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])(?:sk|rk)_(?:live|test|prod)_[A-Za-z0-9]{10,}`),
			replacement: "${1}[REDACTED:stripe-key]",
		},
		{
			name:        "stripe_webhook_secret",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])whsec_[A-Za-z0-9]{18,}`),
			replacement: "${1}[REDACTED:stripe-webhook]",
		},
		{
			name:        "google_api_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])AIza[A-Za-z0-9_-]{26,}`),
			replacement: "${1}[REDACTED:google-api-key]",
		},
		{
			name:        "google_oauth_access_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])ya29\.[A-Za-z0-9_-][A-Za-z0-9._-]{18,}[A-Za-z0-9_-]`),
			replacement: "${1}[REDACTED:google-oauth-token]",
		},
		{
			name:        "google_oauth_client_secret",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])GOCSPX-[A-Za-z0-9_-]{20,}`),
			replacement: "${1}[REDACTED:google-oauth-secret]",
		},
		{
			name:        "gitlab_pat",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])glpat-[A-Za-z0-9_-]{20,}`),
			replacement: "${1}[REDACTED:gitlab-token]",
		},
		{
			name:        "slack_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])xox[bpoase]-[A-Za-z0-9-]{20,}`),
			replacement: "${1}[REDACTED:slack-token]",
		},
		{
			name:        "sendgrid_api_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}`),
			replacement: "${1}[REDACTED:sendgrid-key]",
		},
		{
			name:        "npm_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])npm_[A-Za-z0-9]{30,}`),
			replacement: "${1}[REDACTED:npm-token]",
		},
		{
			name:        "pypi_api_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])pypi-[A-Za-z0-9_-]{24,}`),
			replacement: "${1}[REDACTED:pypi-token]",
		},
		{
			name:        "digitalocean_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])do[por]_v1_[A-Za-z0-9]{20,}`),
			replacement: "${1}[REDACTED:digitalocean-token]",
		},
		{
			name:        "linear_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])lin_(?:api|oauth)_[A-Za-z0-9]{20,}`),
			replacement: "${1}[REDACTED:linear-token]",
		},
		{
			name:        "groq_api_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])gsk_[A-Za-z0-9]{24,}`),
			replacement: "${1}[REDACTED:groq-key]",
		},
		{
			name:        "vault_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])hv[sbr]\.[A-Za-z0-9_-]{20,}`),
			replacement: "${1}[REDACTED:vault-token]",
		},
		{
			name:        "huggingface_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])hf_[A-Za-z0-9]{24,}`),
			replacement: "${1}[REDACTED:hf-token]",
		},
		{
			name:        "azure_account_key",
			re:          regexp.MustCompile(`(?i)(AccountKey\s*=\s*["']?)([A-Za-z0-9+/]{24,}={0,2})`),
			replacement: "${1}[REDACTED:azure-account-key]",
		},
		{
			name:     "jwt_and_jwe_token",
			contains: containsJWTOrJWE,
			apply:    scrubJWTAndJWE,
		},
		// Contextual secret rules (run after vendor token, PEM, and JWT rules
		// so specific markers are preserved and already-redacted values are skipped).
		makeSubmatchRule("url_credentials", urlCredsRe, 2, "[REDACTED:url-password]", isInertRedactedValue),
		makeSubmatchRule("authorization_header", authHeaderRe, 2, "[REDACTED:auth-header]", isInertRedactedValue),
		makeSubmatchRule("cookie_header_json", cookieJSONRe, 2, "[REDACTED:cookie]", isInertRedactedValue),
		makeSubmatchRule("cookie_header_inline", cookieInlineRe, 2, "[REDACTED:cookie]", isInertRedactedValue),
		makeSubmatchRule("cli_secret_flag_quoted", cliFlagQuotedRe, 2, "[REDACTED:cli-secret]", isInertAssignmentValue),
		makeSubmatchRule("cli_secret_flag_unquoted", cliFlagUnquotedRe, 2, "[REDACTED:cli-secret]", isInertAssignmentValue),
		makeSubmatchRule("cli_secret_flag_spaced", cliFlagSpacedRe, 3, "[REDACTED:cli-secret]", isInertAssignmentValue),
		makeSubmatchRule("secret_assignment_quoted", assignQuotedRe, 2, "[REDACTED:credential]", isInertAssignmentValue),
		makeSubmatchRule("secret_assignment_unquoted", assignUnquotedRe, 2, "[REDACTED:credential]", isInertAssignmentValue),
	}
})

func makeSubmatchRule(name string, re *regexp.Regexp, valueGroup int, marker string, skip func(string) bool) rule {
	return rule{
		name: name,
		contains: func(text string) bool {
			for _, idx := range re.FindAllStringSubmatchIndex(text, -1) {
				start, end := idx[2*valueGroup], idx[2*valueGroup+1]
				if start < 0 || end < 0 {
					continue
				}
				if !skip(text[start:end]) {
					return true
				}
			}
			return false
		},
		apply: func(text string) string {
			matches := re.FindAllStringSubmatchIndex(text, -1)
			if len(matches) == 0 {
				return text
			}
			var b strings.Builder
			last := 0
			changed := false
			for _, idx := range matches {
				start, end := idx[2*valueGroup], idx[2*valueGroup+1]
				if start < 0 || end < 0 || start < last {
					continue
				}
				if skip(text[start:end]) {
					continue
				}
				if !changed {
					b.Grow(len(text))
					changed = true
				}
				b.WriteString(text[last:start])
				b.WriteString(marker)
				last = end
			}
			if !changed {
				return text
			}
			b.WriteString(text[last:])
			return b.String()
		},
	}
}

func isInertRedactedValue(raw string) bool {
	v := strings.TrimSpace(raw)
	if len(v) >= 2 && ((v[0] == '"' && v[len(v)-1] == '"') || (v[0] == '\'' && v[len(v)-1] == '\'')) {
		v = strings.TrimSpace(v[1 : len(v)-1])
	}
	if v == "" {
		return true
	}
	if strings.HasPrefix(v, "[REDACTED") && strings.HasSuffix(v, "]") {
		return true
	}
	if v == "<redacted>" || v == "<private key redacted>" ||
		strings.HasPrefix(v, "<redacted>\\n") ||
		strings.HasPrefix(v, "<redacted>\\r") ||
		strings.HasPrefix(v, "<redacted>\\t") {
		return true
	}
	if strings.Trim(v, "*") == "" {
		return true
	}
	return false
}

func isInertAssignmentValue(raw string) bool {
	if isInertRedactedValue(raw) {
		return true
	}
	v := strings.TrimSpace(raw)
	if len(v) < 3 {
		return true
	}
	if strings.HasPrefix(v, "$") || strings.HasPrefix(v, "{{") {
		return true
	}
	switch strings.ToLower(v) {
	case "true", "false", "null", "nil", "none", "undefined":
		return true
	}
	return false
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

func containsJWTOrJWE(text string) bool {
	return len(findJWTAndJWESpans(text)) > 0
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
		b.WriteString("[REDACTED:jwt]")
		last = sp[1]
	}
	b.WriteString(text[last:])
	return b.String()
}

const maxPasses = 8

// Contains reports whether text matches any high-confidence secret pattern.
func Contains(text string) bool {
	for _, r := range rules() {
		if r.contains != nil {
			if r.contains(text) {
				return true
			}
			continue
		}
		if r.re.MatchString(text) {
			return true
		}
	}
	return false
}

// Scrub redacts high-confidence secret token and contextual secret patterns in
// pure Go and verifies convergence before returning. Fails closed if the output
// still matches any secret pattern after maxPasses.
func Scrub(text string) (string, error) {
	if text == "" {
		return "", nil
	}
	cur := text
	for pass := 0; pass < maxPasses; pass++ {
		next := cur
		for _, r := range rules() {
			if r.apply != nil {
				next = r.apply(next)
			} else {
				next = r.re.ReplaceAllString(next, r.replacement)
			}
		}
		if next == cur {
			break
		}
		cur = next
	}
	if Contains(cur) {
		return "", errors.New("fallback redaction did not converge: secret pattern still present")
	}
	return cur, nil
}
