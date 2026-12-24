package secretredact

import (
	"encoding/json"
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
