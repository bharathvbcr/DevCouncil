package durablelog

// The shared scrubber as it was at 440881e74 and 7a1f0f742 (the same file in
// both), with "old" in front of its names: what the log lost then is the least
// it has to lose now. A fixed reference: do not update it with secretredact.

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"regexp"
	"sort"
	"strings"
	"sync"
	"unicode/utf16"
	"unicode/utf8"
)

type oldFallbackSpan struct {
	start  int
	end    int
	marker string
}

type oldFallbackRule struct {
	name        string
	re          *regexp.Regexp
	replacement string
	contains    func(string) bool
	apply       func(string) string
	findSpans   func(string) []oldFallbackSpan
}

// oldFallbackRules holds high-confidence secret token and contextual secret
// patterns for pure-Go defense-in-depth egress scrubbing. Patterns are ordered
// longest/most-specific prefix first, followed by JWT/JWE decoding and
// contextual rules, and use non-alphanumeric leading boundaries (not `\b`,
// because `_` is a word char in regex and must still separate tokens in
// filenames or identifiers). Replacements are inert markers that never
// re-trigger any rule or break JSON/Markdown/SARIF structure.
var oldFallbackRules = sync.OnceValue(func() []oldFallbackRule {
	urlCredsRe := regexp.MustCompile(`([a-zA-Z][a-zA-Z0-9+.-]{1,20}://[^/\s:@"'` + "`" + `]+:)([^/\s@"'` + "`" + `<>]+)(@)`)
	authHeaderRe := regexp.MustCompile(`(?i)((?:["']?Authorization["']?\s*[:=]\s*["']?)(?:Bearer|Basic|Token|Digest|Negotiate|AWS4-HMAC-SHA256)\s+)([^\s"',;\r\n\\` + "`" + `]+)`)
	cookieJSONRe := regexp.MustCompile(`(?i)(["'](?:Set-)?Cookie["']\s*:\s*")((?:[^"\\\r\n]|\\.)+)(")`)
	cookieInlineRe := regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_-])(?:Set-)?Cookie\s*:\s*)([^\r\n"'\\` + "`" + `]+)`)
	cliFlagQuotedRe := regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|secret|client-secret|api-key|apikey|token|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)=["'])([^"'\r\n\\]+)(["'])`)
	cliFlagUnquotedRe := regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|secret|client-secret|api-key|apikey|token|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)=)([^\s"'` + "`" + `\\;,)\r\n]+)`)
	cliFlagSpacedRe := regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|client-secret|api-key|apikey|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)\s+)(["']?)([^\s"'` + "`" + `\\;,)\r\n-][^\s"'` + "`" + `\\;,)\r\n]*)`)
	assignQuotedRe := regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_])["']?(?:[A-Za-z0-9_.-]*[_-])?(?:password|passwd|passphrase|client_secret|api_key|apikey|access_token|refresh_token|auth_token|oauth_token|secret_key|signing_key|encryption_key|master_key|jwt_key|private_key)["']?\s*[:=]\s*["'])([^"'\r\n\\]+)(["'])`)
	assignUnquotedRe := regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_])(?:[A-Za-z0-9_.-]*[_-])?(?:password|passwd|passphrase|client_secret|api_key|apikey|access_token|refresh_token|auth_token|oauth_token|secret_key|signing_key|encryption_key|master_key|jwt_key|private_key)\s*[:=]\s*)([^\s"'` + "`" + `\\;,)\r\n}]+)`)
	azureAccountKeyRe := regexp.MustCompile(`(?i)(AccountKey\s*=\s*["']?)([A-Za-z0-9+/]{24,}={0,2})`)

	return []oldFallbackRule{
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
			name:        "planetscale_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])pscale_tkn_[A-Za-z0-9_-]{20,}`),
			replacement: "${1}[REDACTED:planetscale-token]",
		},
		{
			name:        "doppler_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])dp\.st\.[A-Za-z0-9_.-]{24,}`),
			replacement: "${1}[REDACTED:doppler-token]",
		},
		{
			name:        "mailgun_api_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])key-[0-9a-fA-F]{32}($|[^A-Za-z0-9_-])`),
			replacement: "${1}[REDACTED:mailgun-key]${2}",
		},
		{
			name:        "twilio_api_key",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])SK[0-9a-fA-F]{32}($|[^A-Za-z0-9_-])`),
			replacement: "${1}[REDACTED:twilio-key]${2}",
		},
		{
			name:        "huggingface_token",
			re:          regexp.MustCompile(`(^|[^A-Za-z0-9])hf_[A-Za-z0-9]{24,}`),
			replacement: "${1}[REDACTED:hf-token]",
		},
		oldMakeSubmatchRule("azure_account_key", azureAccountKeyRe, 2, "[REDACTED:azure-account-key]", oldIsInertRedactedValue),
		oldMakeSpanRule("jwt_and_jwe_token", oldFindJWTAndJWESpans, "[REDACTED:jwt]"),
		oldMakeSpanRule("discord_bot_token", oldFindDiscordBotTokenSpans, "[REDACTED:discord-token]"),
		oldMakeSpanRule("telegram_bot_token", oldFindTelegramBotTokenSpans, "[REDACTED:telegram-token]"),
		// Contextual secret rules (run after vendor token, PEM, and JWT rules
		// so specific markers are preserved and already-redacted values are skipped).
		oldMakeSubmatchRule("url_credentials", urlCredsRe, 2, "[REDACTED:url-password]", oldIsInertRedactedValue),
		oldMakeSubmatchRule("authorization_header", authHeaderRe, 2, "[REDACTED:auth-header]", oldIsInertRedactedValue),
		oldMakeSubmatchRule("cookie_header_json", cookieJSONRe, 2, "[REDACTED:cookie]", oldIsInertRedactedValue),
		oldMakeSubmatchRule("cookie_header_inline", cookieInlineRe, 2, "[REDACTED:cookie]", oldIsInertRedactedValue),
		oldMakeSubmatchRule("cli_secret_flag_quoted", cliFlagQuotedRe, 2, "[REDACTED:cli-secret]", oldIsInertAssignmentValue),
		oldMakeSubmatchRule("cli_secret_flag_unquoted", cliFlagUnquotedRe, 2, "[REDACTED:cli-secret]", oldIsInertAssignmentValue),
		oldMakeSubmatchRule("cli_secret_flag_spaced", cliFlagSpacedRe, 3, "[REDACTED:cli-secret]", oldIsInertAssignmentValue),
		oldMakeSubmatchRule("secret_assignment_quoted", assignQuotedRe, 2, "[REDACTED:credential]", oldIsInertAssignmentValue),
		oldMakeSubmatchRule("secret_assignment_unquoted", assignUnquotedRe, 2, "[REDACTED:credential]", oldIsInertAssignmentValue),
	}
})

func oldMakeSpanRule(name string, finder func(string) [][2]int, marker string) oldFallbackRule {
	return oldFallbackRule{
		name: name,
		contains: func(text string) bool {
			return len(finder(text)) > 0
		},
		apply: func(text string) string {
			spans := finder(text)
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
				b.WriteString(marker)
				last = sp[1]
			}
			b.WriteString(text[last:])
			return b.String()
		},
		findSpans: func(text string) []oldFallbackSpan {
			raw := finder(text)
			if len(raw) == 0 {
				return nil
			}
			out := make([]oldFallbackSpan, 0, len(raw))
			for _, sp := range raw {
				out = append(out, oldFallbackSpan{start: sp[0], end: sp[1], marker: marker})
			}
			return out
		},
	}
}

func oldMakeSubmatchRule(name string, re *regexp.Regexp, valueGroup int, marker string, skip func(string) bool) oldFallbackRule {
	return oldFallbackRule{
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
		findSpans: func(text string) []oldFallbackSpan {
			matches := re.FindAllStringSubmatchIndex(text, -1)
			if len(matches) == 0 {
				return nil
			}
			var out []oldFallbackSpan
			for _, idx := range matches {
				start, end := idx[2*valueGroup], idx[2*valueGroup+1]
				if start < 0 || end < 0 || skip(text[start:end]) {
					continue
				}
				out = append(out, oldFallbackSpan{start: start, end: end, marker: marker})
			}
			return out
		},
	}
}

func oldIsInertRedactedValue(raw string) bool {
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

func oldIsInertAssignmentValue(raw string) bool {
	if oldIsInertRedactedValue(raw) {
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

func oldIsB64URLByte(b byte) bool {
	return (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9') || b == '-' || b == '_'
}

func oldIsASCIIAlnum(b byte) bool {
	return (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9')
}

func oldIsValidB64URLSegment(seg string) bool {
	if seg == "" {
		return false
	}
	trimmed := strings.TrimRight(seg, "=")
	if len(seg)-len(trimmed) > 2 || trimmed == "" {
		return false
	}
	for i := 0; i < len(trimmed); i++ {
		if !oldIsB64URLByte(trimmed[i]) {
			return false
		}
	}
	return true
}

func oldDecodeJSONObjectB64URL(seg string) ([]byte, bool) {
	if len(seg) < 8 || !oldIsValidB64URLSegment(seg) {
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

func oldFindJWTHeaderStart(text string, segStart, segEnd int) (int, bool, bool) {
	seg := text[segStart:segEnd]
	if len(seg) < 8 {
		return 0, false, false
	}
	if segStart == 0 || !oldIsASCIIAlnum(text[segStart-1]) {
		if decoded, ok := oldDecodeJSONObjectB64URL(seg); ok {
			return segStart, bytes.Contains(decoded, []byte(`"enc"`)), true
		}
	}
	for i := 0; i < len(seg); i++ {
		if seg[i] == '_' && len(seg)-(i+1) >= 8 {
			if decoded, ok := oldDecodeJSONObjectB64URL(seg[i+1:]); ok {
				return segStart + i + 1, bytes.Contains(decoded, []byte(`"enc"`)), true
			}
		}
	}
	return 0, false, false
}

func oldJwtRunEnd(text string, start int) int {
	end := start
	for end < len(text) {
		b := text[end]
		if oldIsB64URLByte(b) || b == '.' {
			end++
		} else if b == '=' {
			eqEnd := end
			for eqEnd < len(text) && text[eqEnd] == '=' {
				eqEnd++
			}
			if eqEnd-end <= 2 && (eqEnd >= len(text) || !oldIsB64URLByte(text[eqEnd])) {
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

func oldFindJWTAndJWESpans(text string) [][2]int {
	var spans [][2]int
	at := 0
	for at < len(text) {
		if !oldIsB64URLByte(text[at]) && text[at] != '.' {
			at++
			continue
		}
		end := oldJwtRunEnd(text, at)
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

				_, seg1JSON := oldDecodeJSONObjectB64URL(seg1)
				jwtTail := seg1JSON && (seg2 == "" || (len(seg2) >= 10 && oldIsValidB64URLSegment(seg2)))

				jweTail := false
				if i+4 < len(segs) {
					seg3 := text[segs[i+3][0]:segs[i+3][1]]
					seg4 := text[segs[i+4][0]:segs[i+4][1]]
					jweTail = (seg1 == "" || oldIsValidB64URLSegment(seg1)) &&
						len(seg2) >= 10 && oldIsValidB64URLSegment(seg2) &&
						len(seg3) > 0 && oldIsValidB64URLSegment(seg3) &&
						len(seg4) >= 10 && oldIsValidB64URLSegment(seg4)
				}
				if !jwtTail && !jweTail {
					continue
				}
				headerStart, hasEnc, ok := oldFindJWTHeaderStart(text, s0, e0)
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

func oldStartsFallbackToken(text string, at int) bool {
	if at <= 0 {
		return true
	}
	b := text[at-1]
	return !oldIsASCIIAlnum(b) && b != '_'
}

func oldFindDiscordBotTokenSpans(text string) [][2]int {
	var spans [][2]int
	at := 0
	for at < len(text) {
		if !oldIsB64URLByte(text[at]) && text[at] != '.' {
			at++
			continue
		}
		end := at
		for end < len(text) && (oldIsB64URLByte(text[end]) || text[end] == '.') {
			end++
		}
		trimmedEnd := end
		for trimmedEnd > at && text[trimmedEnd-1] == '.' {
			trimmedEnd--
		}
		if trimmedEnd > at && oldStartsFallbackToken(text, at) {
			run := text[at:trimmedEnd]
			parts := strings.Split(run, ".")
			if len(parts) == 3 &&
				len(parts[0]) >= 24 && len(parts[0]) <= 28 &&
				(parts[0][0] == 'M' || parts[0][0] == 'N' || parts[0][0] == 'O') &&
				len(parts[1]) == 6 &&
				len(parts[2]) >= 27 && len(parts[2]) <= 38 {
				hasDigit := false
				for i := 0; i < len(run); i++ {
					if run[i] >= '0' && run[i] <= '9' {
						hasDigit = true
						break
					}
				}
				if hasDigit {
					spans = append(spans, [2]int{at, trimmedEnd})
				}
			}
		}
		at = end
	}
	return spans
}

func oldFindTelegramBotTokenSpans(text string) [][2]int {
	var spans [][2]int
	pos := 0
	for pos < len(text) {
		rel := strings.IndexByte(text[pos:], ':')
		if rel < 0 {
			break
		}
		colon := pos + rel
		pos = colon + 1

		idStart := colon
		for idStart > 0 && text[idStart-1] >= '0' && text[idStart-1] <= '9' {
			idStart--
		}
		idLen := colon - idStart
		if idLen < 8 || idLen > 10 {
			continue
		}
		hasBotPrefix := idStart >= 3 &&
			strings.EqualFold(text[idStart-3:idStart], "bot") &&
			oldStartsFallbackToken(text, idStart-3)
		if !oldStartsFallbackToken(text, idStart) && !hasBotPrefix {
			continue
		}

		secStart := colon + 1
		secEnd := secStart
		for secEnd < len(text) && oldIsB64URLByte(text[secEnd]) {
			secEnd++
		}
		if secEnd-secStart != 35 {
			continue
		}
		hasUpper, hasLower := false, false
		for i := secStart; i < secEnd; i++ {
			b := text[i]
			if b >= 'A' && b <= 'Z' {
				hasUpper = true
			} else if b >= 'a' && b <= 'z' {
				hasLower = true
			}
		}
		if hasUpper && hasLower {
			spans = append(spans, [2]int{idStart, secEnd})
			pos = secEnd
		}
	}
	return spans
}

const (
	oldMaxFallbackPasses       = 8
	oldMaxFallbackDecodePasses = 2
)

type oldDecodeShadowSegment struct {
	dstStart int
	srcStart int
	srcEnd   int
	identity bool
}

type oldDecodeShadowStep struct {
	segments []oldDecodeShadowSegment
	srcLen   int
	dstLen   int
}

func (s *oldDecodeShadowStep) mapByte(p int) (int, int, bool) {
	if p < 0 || p >= s.dstLen || len(s.segments) == 0 {
		return 0, 0, false
	}
	idx := sort.Search(len(s.segments), func(i int) bool {
		return s.segments[i].dstStart > p
	}) - 1
	if idx < 0 {
		return 0, 0, false
	}
	seg := s.segments[idx]
	if seg.identity {
		orig := seg.srcStart + (p - seg.dstStart)
		if orig >= s.srcLen {
			return 0, 0, false
		}
		return orig, orig + 1, true
	}
	return seg.srcStart, seg.srcEnd, true
}

func (s *oldDecodeShadowStep) mapRange(start, end int) (int, int, bool) {
	if start >= end || start < 0 || end > s.dstLen {
		return 0, 0, false
	}
	lo, _, ok1 := s.mapByte(start)
	_, hi, ok2 := s.mapByte(end - 1)
	if !ok1 || !ok2 || lo > hi || hi > s.srcLen {
		return 0, 0, false
	}
	return lo, hi, true
}

type oldDecodeShadowView struct {
	text  string
	steps []oldDecodeShadowStep
}

func (v *oldDecodeShadowView) origRange(start, end int) (int, int, bool) {
	lo, hi := start, end
	for i := len(v.steps) - 1; i >= 0; i-- {
		var ok bool
		lo, hi, ok = v.steps[i].mapRange(lo, hi)
		if !ok {
			return 0, 0, false
		}
	}
	return lo, hi, true
}

func oldHexValByte(b byte) (byte, bool) {
	switch {
	case b >= '0' && b <= '9':
		return b - '0', true
	case b >= 'a' && b <= 'f':
		return b - 'a' + 10, true
	case b >= 'A' && b <= 'F':
		return b - 'A' + 10, true
	default:
		return 0, false
	}
}

func oldParseHexByte(hi, lo byte) (byte, bool) {
	h, ok1 := oldHexValByte(hi)
	l, ok2 := oldHexValByte(lo)
	if !ok1 || !ok2 {
		return 0, false
	}
	return (h << 4) | l, true
}

func oldParseHexUint16(s string) (uint16, bool) {
	if len(s) < 4 {
		return 0, false
	}
	var out uint16
	for i := 0; i < 4; i++ {
		v, ok := oldHexValByte(s[i])
		if !ok {
			return 0, false
		}
		out = (out << 4) | uint16(v)
	}
	return out, true
}

func oldDecodePercentAt(s string, i int) (rune, int, bool) {
	if i+2 >= len(s) || s[i] != '%' {
		return 0, 0, false
	}
	b0, ok := oldParseHexByte(s[i+1], s[i+2])
	if !ok {
		return 0, 0, false
	}
	if b0 < 0x80 {
		return rune(b0), 3, true
	}
	var expected int
	switch {
	case b0&0xE0 == 0xC0:
		expected = 2
	case b0&0xF0 == 0xE0:
		expected = 3
	case b0&0xF8 == 0xF0:
		expected = 4
	default:
		return 0, 0, false
	}
	if i+expected*3 > len(s) {
		return 0, 0, false
	}
	var buf [4]byte
	buf[0] = b0
	for k := 1; k < expected; k++ {
		off := i + k*3
		if s[off] != '%' {
			return 0, 0, false
		}
		bk, ok := oldParseHexByte(s[off+1], s[off+2])
		if !ok {
			return 0, 0, false
		}
		buf[k] = bk
	}
	r, size := utf8.DecodeRune(buf[:expected])
	if r == utf8.RuneError || size != expected {
		return 0, 0, false
	}
	return r, expected * 3, true
}

func oldDecodeJSONUnicodeAt(s string, i int) (rune, int, bool) {
	if i+5 >= len(s) || s[i] != '\\' || s[i+1] != 'u' {
		return 0, 0, false
	}
	code, ok := oldParseHexUint16(s[i+2 : i+6])
	if !ok {
		return 0, 0, false
	}
	if code >= 0xD800 && code <= 0xDBFF {
		if i+11 < len(s) && s[i+6] == '\\' && s[i+7] == 'u' {
			low, ok := oldParseHexUint16(s[i+8 : i+12])
			if ok && low >= 0xDC00 && low <= 0xDFFF {
				r := utf16.DecodeRune(rune(code), rune(low))
				if r != utf8.RuneError {
					return r, 12, true
				}
			}
		}
		return 0, 0, false
	}
	if code >= 0xDC00 && code <= 0xDFFF {
		return 0, 0, false
	}
	return rune(code), 6, true
}

func oldHasFallbackDecodableEscape(s string) bool {
	if strings.IndexByte(s, '%') < 0 && strings.IndexByte(s, '\\') < 0 {
		return false
	}
	for i := 0; i < len(s); i++ {
		if s[i] == '%' {
			if _, _, ok := oldDecodePercentAt(s, i); ok {
				return true
			}
		} else if s[i] == '\\' {
			if _, _, ok := oldDecodeJSONUnicodeAt(s, i); ok {
				return true
			}
		}
	}
	return false
}

func oldDecodeFallbackEscapesStep(src string) (string, oldDecodeShadowStep, bool) {
	if !oldHasFallbackDecodableEscape(src) {
		return "", oldDecodeShadowStep{}, false
	}
	var dst strings.Builder
	dst.Grow(len(src))
	var segs []oldDecodeShadowSegment
	i := 0
	plainStart := 0
	for i < len(src) {
		var r rune
		var consumed int
		var ok bool
		if src[i] == '%' {
			r, consumed, ok = oldDecodePercentAt(src, i)
		} else if src[i] == '\\' {
			r, consumed, ok = oldDecodeJSONUnicodeAt(src, i)
		}
		if ok {
			if plainStart < i {
				segs = append(segs, oldDecodeShadowSegment{
					dstStart: dst.Len(),
					srcStart: plainStart,
					srcEnd:   i,
					identity: true,
				})
				dst.WriteString(src[plainStart:i])
			}
			segs = append(segs, oldDecodeShadowSegment{
				dstStart: dst.Len(),
				srcStart: i,
				srcEnd:   i + consumed,
				identity: false,
			})
			dst.WriteRune(r)
			i += consumed
			plainStart = i
		} else {
			_, size := utf8.DecodeRuneInString(src[i:])
			if size <= 0 {
				size = 1
			}
			i += size
		}
	}
	if plainStart < len(src) {
		segs = append(segs, oldDecodeShadowSegment{
			dstStart: dst.Len(),
			srcStart: plainStart,
			srcEnd:   len(src),
			identity: true,
		})
		dst.WriteString(src[plainStart:])
	}
	out := dst.String()
	return out, oldDecodeShadowStep{
		segments: segs,
		srcLen:   len(src),
		dstLen:   len(out),
	}, true
}

func oldBuildDecodeShadowView(text string) *oldDecodeShadowView {
	cur := text
	var steps []oldDecodeShadowStep
	for pass := 0; pass < oldMaxFallbackDecodePasses; pass++ {
		next, step, ok := oldDecodeFallbackEscapesStep(cur)
		if !ok {
			break
		}
		steps = append(steps, step)
		cur = next
	}
	if len(steps) == 0 {
		return nil
	}
	return &oldDecodeShadowView{text: cur, steps: steps}
}

func oldRuleSpans(rule oldFallbackRule, text string) []oldFallbackSpan {
	if rule.findSpans != nil {
		return rule.findSpans(text)
	}
	matches := rule.re.FindAllStringSubmatchIndex(text, -1)
	if len(matches) == 0 {
		return nil
	}
	marker := rule.replacement
	hasLead := strings.HasPrefix(marker, "${1}")
	hasTrail := strings.HasSuffix(marker, "${2}")
	if hasLead {
		marker = strings.TrimPrefix(marker, "${1}")
	}
	if hasTrail {
		marker = strings.TrimSuffix(marker, "${2}")
	}
	out := make([]oldFallbackSpan, 0, len(matches))
	for _, m := range matches {
		start, end := m[0], m[1]
		if hasLead && len(m) >= 4 && m[3] >= 0 {
			start = m[3]
		}
		if hasTrail && len(m) >= 6 && m[4] >= 0 {
			end = m[4]
		}
		if start < end {
			out = append(out, oldFallbackSpan{start: start, end: end, marker: marker})
		}
	}
	return out
}

func oldFindAllFallbackSpans(text string) []oldFallbackSpan {
	var spans []oldFallbackSpan
	for _, rule := range oldFallbackRules() {
		spans = append(spans, oldRuleSpans(rule, text)...)
	}
	return spans
}

func oldContainsRawFallbackSecret(text string) bool {
	for _, rule := range oldFallbackRules() {
		if rule.contains != nil {
			if rule.contains(text) {
				return true
			}
			continue
		}
		if rule.re.MatchString(text) {
			return true
		}
	}
	return false
}

// ContainsFallbackSecret reports whether text matches any high-confidence
// fallback secret pattern, either directly or after bounded URL/JSON decoding.
func oldContains(text string) bool {
	if oldContainsRawFallbackSecret(text) {
		return true
	}
	if shadow := oldBuildDecodeShadowView(text); shadow != nil {
		return oldContainsRawFallbackSecret(shadow.text)
	}
	return false
}

func oldScrubEncodedShadow(text string) (string, error) {
	shadow := oldBuildDecodeShadowView(text)
	if shadow == nil {
		return text, nil
	}
	shadowSpans := oldFindAllFallbackSpans(shadow.text)
	if len(shadowSpans) == 0 {
		return text, nil
	}
	mapped := make([]oldFallbackSpan, 0, len(shadowSpans))
	for _, sp := range shadowSpans {
		lo, hi, ok := shadow.origRange(sp.start, sp.end)
		if !ok || lo < 0 || hi > len(text) || lo >= hi {
			return "", errors.New("fallback shadow offset mapping failed")
		}
		mapped = append(mapped, oldFallbackSpan{start: lo, end: hi, marker: sp.marker})
	}
	sort.SliceStable(mapped, func(i, j int) bool {
		if mapped[i].start != mapped[j].start {
			return mapped[i].start < mapped[j].start
		}
		return mapped[i].end > mapped[j].end
	})
	merged := make([]oldFallbackSpan, 0, len(mapped))
	for _, sp := range mapped {
		if n := len(merged); n > 0 && sp.start < merged[n-1].end {
			if sp.end > merged[n-1].end {
				merged[n-1].end = sp.end
			}
			continue
		}
		merged = append(merged, sp)
	}
	var b strings.Builder
	b.Grow(len(text))
	last := 0
	for _, sp := range merged {
		if sp.start < last {
			continue
		}
		b.WriteString(text[last:sp.start])
		b.WriteString(sp.marker)
		last = sp.end
	}
	b.WriteString(text[last:])
	return b.String(), nil
}

// ScrubFallback redacts high-confidence secret token and contextual secret
// patterns in pure Go (including bounded URL percent-decoding and JSON Unicode
// unescaping) and verifies convergence before returning. Fails closed if the
// output still matches any secret pattern after oldMaxFallbackPasses.
func oldScrub(text string) (string, error) {
	if text == "" {
		return "", nil
	}
	cur := text
	for pass := 0; pass < oldMaxFallbackPasses; pass++ {
		next := cur
		for _, rule := range oldFallbackRules() {
			if rule.apply != nil {
				next = rule.apply(next)
			} else {
				next = rule.re.ReplaceAllString(next, rule.replacement)
			}
		}
		var err error
		next, err = oldScrubEncodedShadow(next)
		if err != nil {
			return "", err
		}
		if next == cur {
			break
		}
		cur = next
	}
	if oldContains(cur) {
		return "", errors.New("fallback redaction did not converge: secret pattern still present")
	}
	return cur, nil
}
