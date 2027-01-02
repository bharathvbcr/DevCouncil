package secretredact

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"regexp"
	"regexp/syntax"
	"slices"
	"sort"
	"strings"
	"sync"
	"unicode"
	"unicode/utf16"
	"unicode/utf8"
)

type fallbackSpan struct {
	start  int
	end    int
	marker string
}

type fallbackRule struct {
	name        string
	re          *regexp.Regexp
	replacement string
	contains    func(string) bool
	apply       func(string) string
	findSpans   func(string) []fallbackSpan
	needs       [][]string // see literalsOf
}

// possible reports whether the rule can match a text, given that text as folded
// returns it. Go's regexp steps through a long text for every rule, which takes
// far longer than looking for a few words, and most texts hold none of them.
func (r fallbackRule) possible(foldedText string) bool {
	for _, choices := range r.needs {
		if !slices.ContainsFunc(choices, func(word string) bool { return strings.Contains(foldedText, word) }) {
			return false
		}
	}
	return true
}

// folded is text with each letter that (?i) takes for an ASCII one in lower case:
// that includes the Kelvin sign, which ToLower knows, and the long s.
func folded(text string) string {
	return strings.ReplaceAll(strings.ToLower(text), "\u017f", "s")
}

// neededLiterals is literalsOf for a compiled expression.
func neededLiterals(re *regexp.Regexp) [][]string {
	parsed, err := syntax.Parse(re.String(), syntax.Perl)
	if err != nil {
		return nil
	}
	return literalsOf(parsed)
}

// literalsOf returns lists of folded words such that every match of re holds at
// least one word of each list. It leaves out what it cannot tell.
func literalsOf(re *syntax.Regexp) [][]string {
	switch re.Op {
	case syntax.OpLiteral:
		return [][]string{{folded(string(re.Rune))}}
	case syntax.OpCapture, syntax.OpPlus:
		return literalsOf(re.Sub[0])
	case syntax.OpRepeat:
		if re.Min > 0 {
			return literalsOf(re.Sub[0])
		}
	case syntax.OpConcat:
		var all [][]string
		for _, sub := range re.Sub {
			all = append(all, literalsOf(sub)...)
		}
		return all
	case syntax.OpAlternate:
		// Of each branch the list whose shortest word is longest: it is the rarest.
		var any []string
		for _, sub := range re.Sub {
			lists := literalsOf(sub)
			if len(lists) == 0 {
				return nil
			}
			any = append(any, slices.MaxFunc(lists, func(a, b []string) int { return shortest(a) - shortest(b) })...)
		}
		return [][]string{any}
	}
	return nil
}

func shortest(words []string) int {
	n := len(words[0])
	for _, word := range words {
		n = min(n, len(word))
	}
	return n
}

// AuthParams matches the name=value parameters an Authorization scheme can take
// (RFC 9110, 11.4): username="bob", response="x". A quote right after "=" that
// is followed by a delimiter ends the text around the header (a padded token at
// the end of a JSON string), so it opens no value.
const AuthParams = authParam + `(?:[ \t]*,[ \t]*` + authParam + `)*`

const authHeaderMarker = "[REDACTED:auth-header]"

const authParam = `[A-Za-z][A-Za-z0-9_-]*=(?:` + AuthQuoted + "|[^\\s\"',;=\\\\`][^\\s\"',;\\\\`]*)"

// AuthQuoted matches one quoted parameter value; a cut one may lack its end. A
// backslash and what it escapes count as one, and a value whose own quote is
// escaped or single ends before a plain double quote: that one closes the JSON
// string around the header, which has to stay in place. The alternatives are a
// value inside a string inside a string (\\\"), inside a string (\"), in plain
// text, and the same for single quotes.
const AuthQuoted = `(?:\\\\)+\\"` + authFirst + `(?:[^"\\\r\n]|\\[^"\r\n])*(?:\\")?` +
	`|\\"` + authFirst + `(?:\\\\\\"|[^"\\\r\n]|\\[^"\r\n])*(?:\\")?` +
	`|"` + authFirst + `(?:[^"\\\r\n]|\\[^\r\n])*"?` +
	`|(?:\\\\)*\\'` + authFirst + `(?:[^'"\\\r\n]|\\[^'\r\n])*(?:\\')?` +
	`|(?:\\\\)*'` + authFirst + `(?:[^'"\\\r\n]|\\[^\r\n])*'?`

const authFirst = `[^\s"',;:&)}\]\\]`

// fallbackRules holds high-confidence secret token and contextual secret
// patterns for pure-Go defense-in-depth egress scrubbing. Patterns are ordered
// longest/most-specific prefix first, followed by JWT/JWE decoding and
// contextual rules, and use non-alphanumeric leading boundaries (not `\b`,
// because `_` is a word char in regex and must still separate tokens in
// filenames or identifiers). Replacements are inert markers that never
// re-trigger any rule or break JSON/Markdown/SARIF structure.
var fallbackRules = sync.OnceValue(func() []fallbackRule { return newFallbackRules(AuthParams + "|") })

// headerWordRules are fallbackRules with an Authorization value of one word.
var headerWordRules = sync.OnceValue(func() []fallbackRule { return newFallbackRules("") })

// newFallbackRules builds the rules; authValue is what an Authorization value
// can be apart from a word.
func newFallbackRules(authValue string) []fallbackRule {
	urlCredsRe := regexp.MustCompile(`([a-zA-Z][a-zA-Z0-9+.-]{1,20}://[^/\s:@"'` + "`" + `]+:)([^/\s@"'` + "`" + `<>]+)(@)`)
	authHeaderRe := regexp.MustCompile(`(?i)((?:["']?Authorization["']?\s*[:=]\s*["']?)(?:Bearer|Basic|Token|Digest|Negotiate|AWS4-HMAC-SHA256)\s+)(` + authValue + `[^\s"',;\r\n\\` + "`" + `]+)`)
	cookieJSONRe := regexp.MustCompile(`(?i)(["'](?:Set-)?Cookie["']\s*:\s*")((?:[^"\\\r\n]|\\.)+)(")`)
	cookieInlineRe := regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_-])(?:Set-)?Cookie\s*:\s*)([^\r\n"'\\` + "`" + `]+)`)
	cliFlagQuotedRe := regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|secret|client-secret|api-key|apikey|token|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)=["'])([^"'\r\n\\]+)(["'])`)
	cliFlagUnquotedRe := regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|secret|client-secret|api-key|apikey|token|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)=)([^\s"'` + "`" + `\\;,)\r\n]+)`)
	cliFlagSpacedRe := regexp.MustCompile(`(?i)((?:^|[\s"'` + "`" + `])--(?:password|passwd|client-secret|api-key|apikey|access-token|refresh-token|auth-token|oauth-token|oauth2-bearer)\s+)(["']?)([^\s"'` + "`" + `\\;,)\r\n-][^\s"'` + "`" + `\\;,)\r\n]*)`)
	assignQuotedRe := regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_])["']?(?:[A-Za-z0-9_.-]*[_-])?(?:password|passwd|passphrase|client_secret|api_key|apikey|access_token|refresh_token|auth_token|oauth_token|secret_key|signing_key|encryption_key|master_key|jwt_key|private_key)["']?\s*[:=]\s*["'])([^"'\r\n\\]+)(["'])`)
	assignUnquotedRe := regexp.MustCompile(`(?i)((?:^|[^A-Za-z0-9_])(?:[A-Za-z0-9_.-]*[_-])?(?:password|passwd|passphrase|client_secret|api_key|apikey|access_token|refresh_token|auth_token|oauth_token|secret_key|signing_key|encryption_key|master_key|jwt_key|private_key)\s*[:=]\s*)([^\s"'` + "`" + `\\;,)\r\n}]+)`)
	azureAccountKeyRe := regexp.MustCompile(`(?i)(AccountKey\s*=\s*["']?)([A-Za-z0-9+/]{24,}={0,2})`)

	rules := []fallbackRule{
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
		makeSubmatchRule("azure_account_key", azureAccountKeyRe, 2, "[REDACTED:azure-account-key]", isInertRedactedValue),
		makeSpanRule("jwt_and_jwe_token", findJWTAndJWESpans, "[REDACTED:jwt]"),
		makeSpanRule("discord_bot_token", findDiscordBotTokenSpans, "[REDACTED:discord-token]"),
		makeSpanRule("telegram_bot_token", findTelegramBotTokenSpans, "[REDACTED:telegram-token]"),
		// Contextual secret rules (run after vendor token, PEM, and JWT rules
		// so specific markers are preserved and already-redacted values are skipped).
		makeSubmatchRule("url_credentials", urlCredsRe, 2, "[REDACTED:url-password]", isInertRedactedValue),
		makeSubmatchRule("authorization_header", authHeaderRe, 2, authHeaderMarker, isInertRedactedValue),
		makeSubmatchRule("cookie_header_json", cookieJSONRe, 2, "[REDACTED:cookie]", isInertRedactedValue),
		makeSubmatchRule("cookie_header_inline", cookieInlineRe, 2, "[REDACTED:cookie]", isInertRedactedValue),
		makeSubmatchRule("cli_secret_flag_quoted", cliFlagQuotedRe, 2, "[REDACTED:cli-secret]", isInertAssignmentValue),
		makeSubmatchRule("cli_secret_flag_unquoted", cliFlagUnquotedRe, 2, "[REDACTED:cli-secret]", isInertAssignmentValue),
		makeSubmatchRule("cli_secret_flag_spaced", cliFlagSpacedRe, 3, "[REDACTED:cli-secret]", isInertAssignmentValue),
		makeSubmatchRule("secret_assignment_quoted", assignQuotedRe, 2, "[REDACTED:credential]", isInertAssignmentValue),
		makeSubmatchRule("secret_assignment_unquoted", assignUnquotedRe, 2, "[REDACTED:credential]", isInertAssignmentValue),
	}
	for i := range rules {
		if rules[i].re != nil {
			rules[i].needs = neededLiterals(rules[i].re)
		}
	}
	return rules
}

func makeSpanRule(name string, finder func(string) [][2]int, marker string) fallbackRule {
	return fallbackRule{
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
		findSpans: func(text string) []fallbackSpan {
			raw := finder(text)
			if len(raw) == 0 {
				return nil
			}
			out := make([]fallbackSpan, 0, len(raw))
			for _, sp := range raw {
				out = append(out, fallbackSpan{start: sp[0], end: sp[1], marker: marker})
			}
			return out
		},
	}
}

func makeSubmatchRule(name string, re *regexp.Regexp, valueGroup int, marker string, skip func(string) bool) fallbackRule {
	return fallbackRule{
		name:  name,
		needs: neededLiterals(re),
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
		findSpans: func(text string) []fallbackSpan {
			matches := re.FindAllStringSubmatchIndex(text, -1)
			if len(matches) == 0 {
				return nil
			}
			var out []fallbackSpan
			for _, idx := range matches {
				start, end := idx[2*valueGroup], idx[2*valueGroup+1]
				if start < 0 || end < 0 || skip(text[start:end]) {
					continue
				}
				out = append(out, fallbackSpan{start: start, end: end, marker: marker})
			}
			return out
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

func startsFallbackToken(text string, at int) bool {
	if at <= 0 {
		return true
	}
	b := text[at-1]
	return !isASCIIAlnum(b) && b != '_'
}

func findDiscordBotTokenSpans(text string) [][2]int {
	var spans [][2]int
	at := 0
	for at < len(text) {
		if !isB64URLByte(text[at]) && text[at] != '.' {
			at++
			continue
		}
		end := at
		for end < len(text) && (isB64URLByte(text[end]) || text[end] == '.') {
			end++
		}
		trimmedEnd := end
		for trimmedEnd > at && text[trimmedEnd-1] == '.' {
			trimmedEnd--
		}
		if trimmedEnd > at && startsFallbackToken(text, at) {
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

func findTelegramBotTokenSpans(text string) [][2]int {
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
			startsFallbackToken(text, idStart-3)
		if !startsFallbackToken(text, idStart) && !hasBotPrefix {
			continue
		}

		secStart := colon + 1
		secEnd := secStart
		for secEnd < len(text) && isB64URLByte(text[secEnd]) {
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
	maxFallbackPasses         = 8
	maxFallbackDecodePasses   = 3
	minFallbackBase64TokenLen = 20
	maxFallbackBase64TokenLen = 4096
)

type decodeShadowSegment struct {
	dstStart int
	srcStart int
	srcEnd   int
	identity bool
}

type decodeShadowStep struct {
	segments []decodeShadowSegment
	srcLen   int
	dstLen   int
}

func (s *decodeShadowStep) mapByte(p int) (int, int, bool) {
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

func (s *decodeShadowStep) mapRange(start, end int) (int, int, bool) {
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

type decodeShadowView struct {
	text  string
	steps []decodeShadowStep
}

func (v *decodeShadowView) origRange(start, end int) (int, int, bool) {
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

func hexValByte(b byte) (byte, bool) {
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

func parseHexByte(hi, lo byte) (byte, bool) {
	h, ok1 := hexValByte(hi)
	l, ok2 := hexValByte(lo)
	if !ok1 || !ok2 {
		return 0, false
	}
	return (h << 4) | l, true
}

func parseHexUint16(s string) (uint16, bool) {
	if len(s) < 4 {
		return 0, false
	}
	var out uint16
	for i := 0; i < 4; i++ {
		v, ok := hexValByte(s[i])
		if !ok {
			return 0, false
		}
		out = (out << 4) | uint16(v)
	}
	return out, true
}

func decodePercentAt(s string, i int) (rune, int, bool) {
	if i+2 >= len(s) || s[i] != '%' {
		return 0, 0, false
	}
	b0, ok := parseHexByte(s[i+1], s[i+2])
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
		bk, ok := parseHexByte(s[off+1], s[off+2])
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

func decodeJSONUnicodeAt(s string, i int) (rune, int, bool) {
	if i+5 >= len(s) || s[i] != '\\' || s[i+1] != 'u' {
		return 0, 0, false
	}
	code, ok := parseHexUint16(s[i+2 : i+6])
	if !ok {
		return 0, 0, false
	}
	if code >= 0xD800 && code <= 0xDBFF {
		if i+11 < len(s) && s[i+6] == '\\' && s[i+7] == 'u' {
			low, ok := parseHexUint16(s[i+8 : i+12])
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

func decodeJSONSlashAt(s string, i int) (rune, int, bool) {
	if i+1 < len(s) && s[i] == '\\' && s[i+1] == '/' {
		return '/', 2, true
	}
	return 0, 0, false
}

func decodeHexEscapeAt(s string, i int) (rune, int, bool) {
	if i+3 >= len(s) || s[i] != '\\' || s[i+1] != 'x' {
		return 0, 0, false
	}
	b0, ok := parseHexByte(s[i+2], s[i+3])
	if !ok || b0 >= 0x80 {
		return 0, 0, false
	}
	return rune(b0), 4, true
}

func decodeHTMLEntityAt(s string, i int) (rune, int, bool) {
	const maxHTMLDigits = 8
	if i+3 >= len(s) || s[i] != '&' || s[i+1] != '#' {
		return 0, 0, false
	}
	isHex := s[i+2] == 'x' || s[i+2] == 'X'
	j := i + 2
	if isHex {
		j = i + 3
	}
	digitsStart := j
	var code uint32
	for j < len(s) && j-digitsStart < maxHTMLDigits {
		b := s[j]
		var d byte
		var ok bool
		if isHex {
			d, ok = hexValByte(b)
		} else if b >= '0' && b <= '9' {
			d, ok = b-'0', true
		}
		if !ok {
			break
		}
		if isHex {
			code = code*16 + uint32(d)
		} else {
			code = code*10 + uint32(d)
		}
		if code > utf8.MaxRune {
			return 0, 0, false
		}
		j++
	}
	if j == digitsStart || j >= len(s) || s[j] != ';' || code == 0 {
		return 0, 0, false
	}
	r := rune(code)
	if !utf8.ValidRune(r) {
		return 0, 0, false
	}
	return r, j + 1 - i, true
}

func decodeFallbackEscapeAt(s string, i int) (rune, int, bool) {
	switch s[i] {
	case '%':
		return decodePercentAt(s, i)
	case '\\':
		if r, consumed, ok := decodeJSONUnicodeAt(s, i); ok {
			return r, consumed, true
		}
		if r, consumed, ok := decodeHexEscapeAt(s, i); ok {
			return r, consumed, true
		}
		return decodeJSONSlashAt(s, i)
	case '&':
		return decodeHTMLEntityAt(s, i)
	default:
		return 0, 0, false
	}
}

func hasFallbackDecodableEscape(s string) bool {
	if strings.IndexByte(s, '%') < 0 && strings.IndexByte(s, '\\') < 0 && strings.IndexByte(s, '&') < 0 {
		return false
	}
	for i := 0; i < len(s); i++ {
		if _, _, ok := decodeFallbackEscapeAt(s, i); ok {
			return true
		}
	}
	return false
}

func decodeFallbackEscapesStep(src string) (string, decodeShadowStep, bool) {
	if !hasFallbackDecodableEscape(src) {
		return "", decodeShadowStep{}, false
	}
	var dst strings.Builder
	dst.Grow(len(src))
	var segs []decodeShadowSegment
	i := 0
	plainStart := 0
	for i < len(src) {
		if r, consumed, ok := decodeFallbackEscapeAt(src, i); ok {
			if plainStart < i {
				segs = append(segs, decodeShadowSegment{
					dstStart: dst.Len(),
					srcStart: plainStart,
					srcEnd:   i,
					identity: true,
				})
				dst.WriteString(src[plainStart:i])
			}
			segs = append(segs, decodeShadowSegment{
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
		segs = append(segs, decodeShadowSegment{
			dstStart: dst.Len(),
			srcStart: plainStart,
			srcEnd:   len(src),
			identity: true,
		})
		dst.WriteString(src[plainStart:])
	}
	out := dst.String()
	return out, decodeShadowStep{
		segments: segs,
		srcLen:   len(src),
		dstLen:   len(out),
	}, true
}

func isStdBase64BodyByte(b byte) bool {
	return (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9') || b == '+' || b == '/'
}

func base64RunEnd(s string, start int) int {
	end := start
	for end < len(s) && isStdBase64BodyByte(s[end]) {
		end++
	}
	if end < len(s) && s[end] == '=' {
		eqEnd := end
		for eqEnd < len(s) && s[eqEnd] == '=' {
			eqEnd++
		}
		if eqEnd-end <= 2 && (eqEnd >= len(s) || !isStdBase64BodyByte(s[eqEnd])) {
			end = eqEnd
		}
	}
	return end
}

func decodePrintableBase64(token string) (string, bool) {
	if len(token) < minFallbackBase64TokenLen || len(token) > maxFallbackBase64TokenLen {
		return "", false
	}
	body := strings.TrimRight(token, "=")
	pad := len(token) - len(body)
	if len(body) < 4 || pad > 2 || len(body)%4 == 1 {
		return "", false
	}
	if pad > 0 && (len(body)+pad)%4 != 0 {
		return "", false
	}
	raw, err := base64.RawStdEncoding.DecodeString(body)
	if err != nil || len(raw) == 0 || !utf8.Valid(raw) {
		return "", false
	}
	decoded := string(raw)
	for _, r := range decoded {
		if unicode.IsControl(r) && r != '\t' && r != '\n' && r != '\r' {
			return "", false
		}
	}
	return decoded, true
}

func containsBase64FallbackSecret(text string, rules []fallbackRule) bool {
	at := 0
	for at < len(text) {
		if !isStdBase64BodyByte(text[at]) {
			at++
			continue
		}
		end := base64RunEnd(text, at)
		if end-at >= minFallbackBase64TokenLen && end-at <= maxFallbackBase64TokenLen {
			if decoded, ok := decodePrintableBase64(text[at:end]); ok {
				if containsRawFallbackSecret(decoded, rules) {
					return true
				}
			}
		}
		at = end
	}
	return false
}

func findBase64FallbackSpans(text string, rules []fallbackRule) []fallbackSpan {
	var spans []fallbackSpan
	at := 0
	for at < len(text) {
		if !isStdBase64BodyByte(text[at]) {
			at++
			continue
		}
		end := base64RunEnd(text, at)
		if end-at >= minFallbackBase64TokenLen && end-at <= maxFallbackBase64TokenLen {
			if decoded, ok := decodePrintableBase64(text[at:end]); ok {
				if matches := findAllFallbackSpans(decoded, rules); len(matches) > 0 {
					marker := matches[0].marker
					if marker == "" {
						marker = "[REDACTED]"
					}
					spans = append(spans, fallbackSpan{start: at, end: end, marker: marker})
				}
			}
		}
		at = end
	}
	return spans
}

func replaceFallbackSpans(text string, spans []fallbackSpan) string {
	if len(spans) == 0 {
		return text
	}
	sort.SliceStable(spans, func(i, j int) bool {
		if spans[i].start != spans[j].start {
			return spans[i].start < spans[j].start
		}
		return spans[i].end > spans[j].end
	})
	merged := make([]fallbackSpan, 0, len(spans))
	for _, sp := range spans {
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
	return b.String()
}

func scrubBase64Tokens(text string, rules []fallbackRule) string {
	spans := findBase64FallbackSpans(text, rules)
	if len(spans) == 0 {
		return text
	}
	return replaceFallbackSpans(text, spans)
}

func buildDecodeShadowView(text string) *decodeShadowView {
	cur := text
	var steps []decodeShadowStep
	for pass := 0; pass < maxFallbackDecodePasses; pass++ {
		next, step, ok := decodeFallbackEscapesStep(cur)
		if !ok {
			break
		}
		steps = append(steps, step)
		cur = next
	}
	if len(steps) == 0 {
		return nil
	}
	return &decodeShadowView{text: cur, steps: steps}
}

func ruleSpans(rule fallbackRule, text string) []fallbackSpan {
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
	out := make([]fallbackSpan, 0, len(matches))
	for _, m := range matches {
		start, end := m[0], m[1]
		if hasLead && len(m) >= 4 && m[3] >= 0 {
			start = m[3]
		}
		if hasTrail && len(m) >= 6 && m[4] >= 0 {
			end = m[4]
		}
		if start < end {
			out = append(out, fallbackSpan{start: start, end: end, marker: marker})
		}
	}
	return out
}

func findAllFallbackSpans(text string, rules []fallbackRule) []fallbackSpan {
	var spans []fallbackSpan
	lower := folded(text)
	for _, rule := range rules {
		if rule.possible(lower) {
			spans = append(spans, ruleSpans(rule, text)...)
		}
	}
	return spans
}

func containsRawFallbackSecret(text string, rules []fallbackRule) bool {
	lower := folded(text)
	for _, rule := range rules {
		if !rule.possible(lower) {
			continue
		}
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
func Contains(text string) bool { return contains(text, fallbackRules()) }

func contains(text string, rules []fallbackRule) bool {
	if containsRawFallbackSecret(text, rules) || containsBase64FallbackSecret(text, rules) {
		return true
	}
	if shadow := buildDecodeShadowView(text); shadow != nil {
		return containsRawFallbackSecret(shadow.text, rules) || containsBase64FallbackSecret(shadow.text, rules)
	}
	return false
}

// closingQuoteRe matches a double quote before what can follow a JSON string.
var closingQuoteRe = sync.OnceValue(func() *regexp.Regexp {
	return regexp.MustCompile(`"\s*(?:$|[:}\]]|,\s*(?:["\[{0-9-]|true\b|false\b|null\b))`)
})

// jsonStringEnd returns where the JSON string that text[from] is in ends, or
// len(text) if no quote after from looks like its end.
func jsonStringEnd(text string, from int) int {
	for pos := from; ; {
		loc := closingQuoteRe().FindStringIndex(text[pos:])
		if loc == nil {
			return len(text)
		}
		quote := pos + loc[0]
		before := strings.TrimRight(text[:quote], `\`)
		if (quote-len(before))%2 == 0 {
			return quote
		}
		pos = quote + 1
	}
}

func scrubEncodedShadow(text string, rules []fallbackRule) (string, error) {
	shadow := buildDecodeShadowView(text)
	if shadow == nil {
		return text, nil
	}
	shadowSpans := findAllFallbackSpans(shadow.text, rules)
	shadowSpans = append(shadowSpans, findBase64FallbackSpans(shadow.text, rules)...)
	if len(shadowSpans) == 0 {
		return text, nil
	}
	mapped := make([]fallbackSpan, 0, len(shadowSpans))
	// The end of the JSON string that a header is in, good for every position from
	// stringFrom to stringEnd. Looked up anew for each header, a text with many
	// headers in one string, or in none, would be read again for every one.
	stringFrom, stringEnd := 0, -1
	for _, sp := range shadowSpans {
		lo, hi, ok := shadow.origRange(sp.start, sp.end)
		if !ok || lo < 0 || hi > len(text) || lo >= hi {
			return "", errors.New("fallback shadow offset mapping failed")
		}
		if sp.marker == authHeaderMarker {
			// The quote that opened the value may have been encoded and the one
			// that ended it not: that one closes the JSON string.
			if lo < stringFrom || lo > stringEnd {
				stringFrom, stringEnd = lo, jsonStringEnd(text, lo)
			}
			hi = min(hi, stringEnd)
		}
		mapped = append(mapped, fallbackSpan{start: lo, end: hi, marker: sp.marker})
	}
	return replaceFallbackSpans(text, mapped), nil
}

// ScrubFallback redacts high-confidence secret token and contextual secret
// patterns in pure Go (including bounded URL percent-decoding and JSON Unicode
// unescaping) and verifies convergence before returning. Fails closed if the
// output still matches any secret pattern after maxFallbackPasses.
func Scrub(text string) (string, error) { return scrub(text, fallbackRules()) }

// ScrubHeaderWords is Scrub, except that it takes one word after an
// Authorization scheme and leaves the parameters that follow. A parameter can
// hold a key whose value comes after it, so a caller with rules of its own for
// keys has to see both results.
func ScrubHeaderWords(text string) (string, error) { return scrub(text, headerWordRules()) }

func scrub(text string, rules []fallbackRule) (string, error) {
	if text == "" {
		return "", nil
	}
	cur := text
	for pass := 0; pass < maxFallbackPasses; pass++ {
		next, lower := cur, folded(cur)
		for _, rule := range rules {
			if !rule.possible(lower) {
				continue
			}
			before := next
			if rule.apply != nil {
				next = rule.apply(next)
			} else {
				next = rule.re.ReplaceAllString(next, rule.replacement)
			}
			if next != before {
				lower = folded(next)
			}
		}
		next = scrubBase64Tokens(next, rules)
		var err error
		next, err = scrubEncodedShadow(next, rules)
		if err != nil {
			return "", err
		}
		if next == cur {
			break
		}
		cur = next
	}
	if contains(cur, rules) {
		return "", errors.New("fallback redaction did not converge: secret pattern still present")
	}
	return cur, nil
}
