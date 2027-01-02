package secretredact

import (
	"encoding/base64"
	"encoding/json"
	"math/rand/v2"
	"regexp"
	"slices"
	"strings"
	"testing"
)

func TestScrubAndContains(t *testing.T) {
	googleOAuth := "ya29." + "a0AfH6SMC_" + strings.Repeat("AbCd1234", 4)
	sendgridKey := "SG." + "aB12cD34eF56gH78iJ90kL" + "." + "mN12oP34qR56sT78uV90wX12yZ34aB56cD78eF90gH1"
	pypiTok := "pypi-" + "AgEIcHlwaS5vcmc" + strings.Repeat("CjAxMjM0NTY3ODk", 5)
	doTok := "dop_v1_" + strings.Repeat("0123456789abcdef", 4)
	linearTok := "lin_api_" + strings.Repeat("AbCdEf0123456789", 2) + "abcdefgh"
	groqKey := "gsk_" + strings.Repeat("AbCdEf0123456789", 3) + "abcd"
	vaultTok := "hvs." + "CAESIJ" + strings.Repeat("AbCdEf0123456789", 2)
	azureKey := strings.Repeat("AbCdEf0123456789+/aB", 4) + "abcdef=="
	jwtAlgNone := "ey" + "JhbGciOiJub25lIn0." + "ey" + "JzdWIiOiIxMjM0NTY3ODkwIn0."

	cases := []struct {
		name   string
		input  string
		secret string
		marker string
	}{
		{"google_oauth", "tok=" + googleOAuth, googleOAuth, "[REDACTED:google-oauth-token]"},
		{"sendgrid", "sg=" + sendgridKey, sendgridKey, "[REDACTED:sendgrid-key]"},
		{"pypi", "pypi=" + pypiTok, pypiTok, "[REDACTED:pypi-token]"},
		{"digitalocean", "do=" + doTok, doTok, "[REDACTED:digitalocean-token]"},
		{"linear", "lin=" + linearTok, linearTok, "[REDACTED:linear-token]"},
		{"groq", "groq=" + groqKey, groqKey, "[REDACTED:groq-key]"},
		{"vault", "vault=" + vaultTok, vaultTok, "[REDACTED:vault-token]"},
		{"azure_account_key", "AccountKey=" + azureKey + ";EndpointSuffix=core.windows.net", azureKey, "[REDACTED:azure-account-key]"},
		{"cookie", "Cookie: session_id=s3cr3tVal99; theme=dark", "s3cr3tVal99", "[REDACTED:cookie]"},
		{"jwt_alg_none", "jwt=" + jwtAlgNone, "eyJhbGciOiJub25lIn0", "[REDACTED:jwt]"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if !Contains(tc.input) {
				t.Fatalf("Contains(%q) = false, want true", tc.input)
			}
			got, err := Scrub(tc.input)
			if err != nil {
				t.Fatalf("Scrub error: %v", err)
			}
			if strings.Contains(got, tc.secret) {
				t.Fatalf("Scrub leaked %q in %q", tc.secret, got)
			}
			if !strings.Contains(got, tc.marker) {
				t.Fatalf("Scrub = %q, want marker %q", got, tc.marker)
			}
			if Contains(got) {
				t.Fatalf("Contains(%q) = true after Scrub", got)
			}
			again, err := Scrub(got)
			if err != nil || again != got {
				t.Fatalf("Scrub not idempotent: got %q, err=%v (want %q)", again, err, got)
			}
		})
	}

	if got, err := Scrub(""); err != nil || got != "" {
		t.Fatalf("Scrub(\"\") = (%q, %v), want (\"\", nil)", got, err)
	}
	benign := "usage input_tokens=1234 output_tokens=56 commit=0123456789abcdef0123456789abcdef01234567"
	if got, err := Scrub(benign); err != nil || got != benign {
		t.Fatalf("Scrub altered benign text: got (%q, %v), want %q", got, err, benign)
	}
}

// A header value can be a list of name=value parameters, the credential in any
// of them and in quotes.
func TestScrubAuthorizationParameters(t *testing.T) {
	const marker = "[REDACTED:auth-header]"
	secret := "wren" + "7fox"
	cases := []struct{ name, in, want string }{
		{"quoted", `Authorization: Token token="` + secret + `" status=401`, "Authorization: Token " + marker + " status=401"},
		{"later", `Authorization: Digest username="bob", nc=1, response="` + secret + `"`, "Authorization: Digest " + marker},
		{"later_unquoted", "Authorization: AWS4-HMAC-SHA256 Credential=bob/s3, Signature=" + secret + "\nHost: x", "Authorization: AWS4-HMAC-SHA256 " + marker + "\nHost: x"},
		{"escaped", `{"h":"Authorization: Token token=\"` + secret + `\"","n":1}`, `{"h":"Authorization: Token ` + marker + `","n":1}`},
		{"padding", `{"Authorization":"Basic ` + secret + `=","n":1}`, `{"Authorization":"Basic ` + marker + `","n":1}`},
		{"next_field", "Authorization: Bearer " + secret + ", status=401", "Authorization: Bearer " + marker + ", status=401"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := Scrub(tc.in)
			if err != nil {
				t.Fatal(err)
			}
			if got != tc.want {
				t.Errorf("Scrub(%q) = %q, want %q", tc.in, got, tc.want)
			}
			if Contains(got) {
				t.Errorf("Contains(%q) = true after Scrub", got)
			}
		})
	}
}

// JSON text stays JSON, wherever a header value inside one of its strings was
// cut off.
func TestScrubKeepsJSONValid(t *testing.T) {
	frags := []string{
		`t="`, `t='`, "ab" + "c1", `" `, "'", `, u=`, `\`, `%22`, `\u0022`,
	}
	wrap := func(s string) []string {
		str, err := json.Marshal(s)
		if err != nil {
			t.Fatal(err)
		}
		nested, err := json.Marshal(string(str))
		if err != nil {
			t.Fatal(err)
		}
		return []string{
			`{"h":` + string(str) + `,"n":1}`,
			`["x",` + string(str) + ", true]",
			"{\n  " + string(str) + ": {\"h\": " + string(str) + "\n}}",
			`{"h":` + string(nested) + `,"y":"it's"}`,
			// An encoded quote is content; the string ends at the next plain one.
			`{"h":` + strings.NewReplacer(`\\`, `\\`, `\"`, `\u0022`).Replace(string(str)) + `, "n":"x"}`,
		}
	}
	seen := map[string]bool{}
	failed := 0
	const start = "Authorization: Token "
	for _, a := range frags {
		for _, b := range frags {
			for _, c := range frags {
				text := start + a + b + c
				for cut := len(start); cut <= len(text); cut++ {
					if seen[text[:cut]] {
						continue
					}
					seen[text[:cut]] = true
					for _, in := range wrap(text[:cut]) {
						if !json.Valid([]byte(in)) {
							t.Fatalf("the test wrote invalid JSON: %s", in)
						}
						got, err := Scrub(in)
						if err != nil || !json.Valid([]byte(got)) {
							t.Errorf("Scrub(%s) = %s, %v", in, got, err)
							if failed++; failed > 20 {
								t.Fatal("too many failures")
							}
						}
					}
				}
			}
		}
	}
}

// The end of a JSON string is looked for once per string and pass, however many
// headers the string holds. The searches are counted: each can read the rest of
// the text, so one per header would make the work grow with the square of it.
func TestScrubLooksForAStringEndOnce(t *testing.T) {
	search := closingQuoteRe
	defer func() { closingQuoteRe = search }()
	calls := 0
	closingQuoteRe = func() *regexp.Regexp {
		calls++
		return search()
	}
	const header = "%41uthorization: Token ab" + "c1 "
	for name, wrap := range map[string]func(string) string{
		"no string":     func(s string) string { return s },
		"one string":    func(s string) string { return `{"h":"` + s + `"}` },
		"after its end": func(s string) string { return `{"h":"` + header + `"} ` + s },
	} {
		t.Run(name, func(t *testing.T) {
			count := func(headers int) int {
				calls = 0
				got, err := Scrub(wrap(strings.Repeat(header, headers)))
				if err != nil {
					t.Fatal(err)
				}
				if strings.Contains(got, "abc1") {
					t.Errorf("a value is left with %d headers", headers)
				}
				return calls
			}
			small, large := count(50), count(400)
			if small == 0 {
				t.Fatal("no search was counted")
			}
			if large > small {
				t.Errorf("%d searches for 50 headers, %d for 400", small, large)
			}
		})
	}
}

// An end that was found belongs to its own string only.
func TestScrubFindsTheEndOfEachString(t *testing.T) {
	const value, marker = `%41uthorization: Token t=%22ab` + `c1`, "%41uthorization: Token [REDACTED:auth-header]"
	in := `["` + value + ` ` + value + `","` + value + `",{"h":"` + value + `"}]`
	want := `["` + marker + `","` + marker + `",{"h":"` + marker + `"}]`
	got, err := Scrub(in)
	if err != nil || got != want {
		t.Errorf("Scrub(%s) = %s, %v, want %s", in, got, err, want)
	}
}

// Leaving out the rules whose words a text lacks changes no result.
func TestARuleIsOnlyLeftOutWhenItCannotMatch(t *testing.T) {
	token := strings.Repeat("aB3dE6gH", 6)
	fragments := []string{
		"-----BEGIN ", "-----BEGIN... (12 chars)", "-----END ", "RSA PRIVATE KEY", "-----", "AKIA", "A3TX", "github_pat_", "ghp_", "sk-ant-", "sk-proj-", "sk-or-v1-",
		"sk-", "rk_live_", "whsec_", "AIza", "ya29.", "GOCSPX-", "glpat-", "xoxb-", "SG.", "npm_", "pypi-", "dop_v1_", "lin_api_", "gsk_", "hvs.", "pscale_tkn_",
		"dp.st.", "key-", "SK", "hf_", "AccountKey=", "https://bob:", "@", "Authorization: ", "BEARER ", "Digest username=", "\"Cookie\": \"", "Set-Cookie: ", " --api-key ",
		" --token=", " --oauth2-bearer=", "PASSWORD=", "pa\u017fsword=", "\u017fecret_key: ", "api_\u212aey=", "to\u212aen", "x_client_secret=", "%70assword%3D", "\\u0070asswd=",
		"\"", "'", " ", "\n", ".", "=", "é", "\xff", token, token[:32], strings.Repeat("0123456789abcdef", 2), strings.Repeat("ABCDEFGH", 3), "hunter2secret",
	}
	all := slices.Clone(fallbackRules())
	for i := range all {
		if all[i].needs == nil && all[i].re != nil {
			t.Errorf("%s: no word that every match holds", all[i].name)
		}
		all[i].needs = nil
	}
	rng := rand.New(rand.NewPCG(1, 2))
	matched := 0
	for range 1_500 {
		var b strings.Builder
		for range 1 + rng.IntN(8) {
			b.WriteString(fragments[rng.IntN(len(fragments))])
		}
		text := b.String()
		want, wantErr := scrub(text, all)
		got, err := Scrub(text)
		if got != want || (err == nil) != (wantErr == nil) || Contains(text) != contains(text, all) {
			t.Fatalf("%q: got %q, %v, want %q, %v", text, got, err, want, wantErr)
		}
		if want != text {
			matched++
		}
	}
	if matched < 500 {
		t.Errorf("only %d texts held a secret", matched)
	}
	for _, text := range []string{"pa\u017fsword=hunter2xyz", "\u017fecret_\u212aey=hunter2xyz", "Coo\u212aie: a=hunter2xyz"} {
		if got, err := Scrub(text); err != nil || strings.Contains(got, "hunter2xyz") {
			t.Errorf("%q: got %q, %v", text, got, err)
		}
	}
}

func TestExtendedShadowDecodersAndBase64ScannerBypasses(t *testing.T) {
	ghpTail := "0123456789abcdefghijklmnopqrstuvwxyzAB"
	ghpPlain := "ghp" + "_" + ghpTail
	b64GHP := base64.StdEncoding.EncodeToString([]byte(ghpPlain))
	openaiTail := "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"

	cases := []struct {
		name  string
		input string
		leak  string
	}{
		{
			name:  "bypass-json-escaped-slash-dsn",
			input: `{"dsn":"postgres:\/` + `\/admin:s3cr3tP4ssw0rd@db.internal:5432\/prod"}`,
			leak:  "s3cr3tP4ssw0rd",
		},
		{
			name:  "bypass-hex-escape-ghp",
			input: `{"val":"ghp\x` + `5f` + ghpTail + `"}`,
			leak:  ghpTail,
		},
		{
			name:  "bypass-html-entity-dec-ghp",
			input: `<p>ghp&#` + `95;` + ghpTail + `</p>`,
			leak:  ghpTail,
		},
		{
			name:  "bypass-html-entity-hex-ghp",
			input: `<p>ghp&#x` + `5f;` + ghpTail + `</p>`,
			leak:  ghpTail,
		},
		{
			name:  "bypass-triple-url-encoded-openai",
			input: "https://api.example.com/?k=sk%25" + "252Dproj%25" + "252D" + openaiTail,
			leak:  openaiTail,
		},
		{
			name:  "bypass-base64-ghp",
			input: "payload=" + b64GHP,
			leak:  b64GHP,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if !Contains(tc.input) {
				t.Fatalf("Contains(%q) = false, want true", tc.input)
			}
			got, err := Scrub(tc.input)
			if err != nil {
				t.Fatalf("Scrub(%q) error: %v", tc.input, err)
			}
			if strings.Contains(got, tc.leak) {
				t.Fatalf("Scrub leaked %q in %q", tc.leak, got)
			}
			if Contains(got) {
				t.Fatalf("Contains(%q) = true after Scrub", got)
			}
			again, err := Scrub(got)
			if err != nil || again != got {
				t.Fatalf("Scrub not idempotent: got %q, err=%v (want %q)", again, err, got)
			}
		})
	}

	// Verify exact span preservation for JSON-escaped slash DSN and Base64 token.
	dsnOut, err := Scrub(cases[0].input)
	if err != nil {
		t.Fatalf("Scrub DSN error: %v", err)
	}
	if !strings.HasPrefix(dsnOut, `{"dsn":"postgres:\/\/admin:`) || !strings.HasSuffix(dsnOut, `@db.internal:5432\/prod"}`) {
		t.Fatalf("unexpected DSN redaction span: %q", dsnOut)
	}
	b64Out, err := Scrub(cases[5].input)
	if err != nil {
		t.Fatalf("Scrub Base64 error: %v", err)
	}
	if !strings.HasPrefix(b64Out, "payload=[REDACTED:") {
		t.Fatalf("unexpected Base64 redaction span: %q", b64Out)
	}
}

func TestExtendedShadowDecodersAndBase64ScannerBenignAndInvalid(t *testing.T) {
	benignB64 := base64.StdEncoding.EncodeToString([]byte("hello world, this is a benign log payload!"))
	binaryB64 := base64.StdEncoding.EncodeToString([]byte{0x00, 0x01, 0x02, 0xFF, 0xFE, 0x07, 0x1B, 0x7F, 0x80, 0x90, 0xA0, 0xB0, 0xC0, 0xD0, 0xE0, 0xF0})
	oversizedB64 := strings.Repeat("A", maxFallbackBase64TokenLen+64)

	benignCases := []string{
		`{"path":"https:\/\/example.com\/docs\/v1\/index.html"}`,
		`note=\x48\x65\x6c\x6c\x6f \xZZ \xff`,
		`<p>a &amp; b &#65; &#x42; &#0; &#55296; &#xD800; &#xDFFF; &#1114112; &#x110000; &#; &#x; &#999999999;</p>`,
		`https://example.com/?q=hello%252520world&page=2`,
		"note=" + benignB64,
		"blob=" + binaryB64,
		"huge=" + oversizedB64,
		"plain log line without any escapes or long base64 tokens",
	}

	for _, line := range benignCases {
		if Contains(line) {
			t.Errorf("Contains(%q) = true, want false", line)
		}
		got, err := Scrub(line)
		if err != nil || got != line {
			t.Errorf("Scrub(%q) = (%q, %v), want unchanged", line, got, err)
		}
	}

	for _, invalid := range []string{"&#0;", "&#55296;", "&#xD800;", "&#xDFFF;", "&#1114112;", "&#x110000;", "&#;", "&#x;"} {
		if _, _, ok := decodeHTMLEntityAt(invalid, 0); ok {
			t.Errorf("decodeHTMLEntityAt(%q) succeeded, want false", invalid)
		}
	}
	if r, n, ok := decodeHTMLEntityAt("&#95;", 0); !ok || r != '_' || n != 5 {
		t.Errorf("decodeHTMLEntityAt(&#95;) = (%q, %d, %v), want ('_', 5, true)", r, n, ok)
	}
	if r, n, ok := decodeHTMLEntityAt("&#x5f;", 0); !ok || r != '_' || n != 6 {
		t.Errorf("decodeHTMLEntityAt(&#x5f;) = (%q, %d, %v), want ('_', 6, true)", r, n, ok)
	}
	if r, n, ok := decodeHTMLEntityAt("&#X5F;", 0); !ok || r != '_' || n != 6 {
		t.Errorf("decodeHTMLEntityAt(&#X5F;) = (%q, %d, %v), want ('_', 6, true)", r, n, ok)
	}
	if r, n, ok := decodeHexEscapeAt(`\x5f`, 0); !ok || r != '_' || n != 4 {
		t.Errorf(`decodeHexEscapeAt(\x5f) = (%q, %d, %v), want ('_', 4, true)`, r, n, ok)
	}
	if _, _, ok := decodeHexEscapeAt(`\xff`, 0); ok {
		t.Errorf(`decodeHexEscapeAt(\xff) succeeded, want false`)
	}
	if r, n, ok := decodeJSONSlashAt(`\/`, 0); !ok || r != '/' || n != 2 {
		t.Errorf(`decodeJSONSlashAt(\/) = (%q, %d, %v), want ('/', 2, true)`, r, n, ok)
	}
	if _, ok := decodePrintableBase64(binaryB64); ok {
		t.Errorf("decodePrintableBase64(binaryB64) succeeded, want false")
	}
	if _, ok := decodePrintableBase64(oversizedB64); ok {
		t.Errorf("decodePrintableBase64(oversizedB64) succeeded, want false")
	}
}
