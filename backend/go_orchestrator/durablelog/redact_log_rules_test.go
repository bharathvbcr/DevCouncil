package durablelog

import (
	"encoding/base64"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
)

// The rules only the log has. Samples are assembled at run time so that the
// file holds no literal that looks like a credential.
func TestRedactLogOnlyRules(t *testing.T) {
	const (
		auth = "[REDACTED:auth-header]"
		pem  = "[REDACTED:private-key]"
		sk   = "[REDACTED:sk-key]"
		ghp  = "[REDACTED:github-token]"
	)
	opaque := "Zx9" + "kQ27vT" + "mB41pLw8"
	vendor := "ghp" + "_" + strings.Repeat("a1B2", 9)
	letters := "zxkq" + "vtmb" + "plwn"
	begin := "-----BEGIN " + "PRIVATE KEY-----"
	body := "MIIEvQIBADANBg" + "kqhkiG9w0BAQEF"

	cases := []struct{ name, in, want, secret string }{
		{"pem_no_footer", "bad key " + begin + "\n" + body + "\n" + body, "bad key " + pem, body},
		{"pem_no_footer_escaped", `key="` + begin + `\n` + body, `key="` + pem, body},
		{"pem_encrypted_no_footer", "-----BEGIN RSA " + "PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\n" + body, pem, body},
		{"pem_complete_keeps_tail", begin + "\n" + body + "\n-----END " + "PRIVATE KEY----- after", pem + " after", body},

		{"auth_no_scheme", "Authorization: " + opaque + " status=401", "Authorization: " + auth + " status=401", opaque},
		{"auth_no_scheme_letters", "Authorization: " + letters, "Authorization: " + auth, letters},
		{"auth_unknown_scheme", "Authorization: ApiKey " + opaque + " status=401", "Authorization: " + auth + " status=401", opaque},
		{"auth_unknown_scheme_vendor_token", "Authorization: ApiKey " + vendor + " status=401", "Authorization: " + auth + " " + ghp + " status=401", vendor},
		{"auth_unknown_scheme_prefixed_vendor_token", "Authorization: ApiKey v1:" + vendor + " status=401", "Authorization: " + auth + " status=401", vendor},
		{"auth_no_scheme_prefixed_vendor_token", "Authorization: v1:" + vendor + " status=401", "Authorization: " + auth + " status=401", vendor},
		{"auth_json", `{"Authorization":"` + opaque + `","n":1}`, `{"Authorization":"` + auth + `","n":1}`, opaque},
		{"auth_escaped_json", `body="{\"Authorization\":\"` + opaque + `\"}"`, `body="{\"Authorization\":\"` + auth + `\"}"`, opaque},
		{"auth_go_header_map", "map[Authorization:[" + opaque + "] Accept:[*/*]]", "map[Authorization:[" + auth + "] Accept:[*/*]]", opaque},
		{"auth_go_header_map_scheme", "map[Authorization:[Bearer " + letters + "]]", "map[Authorization:[Bearer " + auth + "]]", letters},
		{"auth_twice", "Authorization: a1 Authorization: " + opaque, "Authorization: " + auth + " Authorization: " + auth, opaque},

		{"bare_bearer", "rejected Bearer " + opaque + " from host", "rejected Bearer " + auth + " from host", opaque},
		{"bare_basic", "sent basic " + "dXNlcjpwYXNz" + "d29yZA==", "sent basic " + auth, "dXNlcjpwYXNz"},

		{"sk_16", "key sk-" + "abcdefgh" + "ijklmnop", "key " + sk, "abcdefgh" + "ijklmnop"},
		{"sk_dashed", "key sk-" + "live-9aB3-cD4e" + "_F5gH6", "key " + sk, "9aB3-cD4e"},
	}

	dir := t.TempDir()
	l, err := Open(opts(dir, newClock(time.Now())))
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			out := Redact(tc.in)
			if out != tc.want {
				t.Errorf("Redact(%q) = %q, want %q", tc.in, out, tc.want)
			}
			if again := Redact(out); again != out {
				t.Errorf("Redact is not idempotent on %q: got %q", out, again)
			}
			if redact.ContainsFallbackSecret(out) {
				t.Errorf("Redact(%q) = %q still matches the fallback scrubber", tc.in, out)
			}
		})
		l.Slog().Error(tc.in, "value", tc.in)
	}
	closeLog(t, l)
	persisted := read(t, filepath.Join(dir, "devcouncil.log"))
	for _, tc := range cases {
		if strings.Contains(persisted, tc.secret) {
			t.Errorf("devcouncil.log holds the %s secret:\n%s", tc.name, persisted)
		}
	}
}

func TestRedactLogOnlyRulesKeepProse(t *testing.T) {
	for _, in := range []string{
		"basic authentication is disabled",
		"Basic authentication-configuration is missing",
		"bearer tokens are not supported here",
		"Bearer abc123 is too short",
		"authorization is required for endpoint 12345678",
		"Authorization: Bearer",
		"installed sk-learn-contrib-packages",
		"task-sk-1 risk-assessment-2024-report-final",
		"-----BEGIN CERTIFICATE-----\nMIIabc",
		"-----BEGIN " + "PUBLIC KEY-----\nMIIabc",
	} {
		if got := Redact(in); got != in {
			t.Errorf("Redact(%q) = %q, want it unchanged", in, got)
		}
	}
}

// A key that straddles the input cut loses its footer.
func TestRedactPrivateKeyAcrossInputCut(t *testing.T) {
	body := strings.Repeat("Qk3x", 64)
	in := strings.Repeat("a ", maxRedactInput/2-64) + "-----BEGIN " + "PRIVATE KEY-----\n" + body + "\n-----END " + "PRIVATE KEY-----"
	out := Redact(in)
	if strings.Contains(out, "Qk3x") {
		t.Errorf("key body survived the cut: %q", out[len(out)-200:])
	}
	if !strings.HasSuffix(out, "[REDACTED:private-key]") {
		t.Errorf("no private-key marker at the end: %q", out[len(out)-60:])
	}
}

// Fragments in every order: one rule's output is another's input, and none of
// it may change on a second pass.
func TestRedactIsIdempotentAcrossRules(t *testing.T) {
	frags := []string{
		"Authorization: ", "Authorization:[", `"authorization":"`, "Bearer ", "basic ", "ApiKey ", "token=", "tokens: ",
		"Zx9" + "kQ27vTmB41pLw8 ", "sk-" + "a1b2c3d4e5f6a7b8 ", "ghp" + "_" + strings.Repeat("a1B2", 9) + " ", "v1:", "word ", "12345678 ", "status=401 ", "] ", `" `, "\n",
	}
	for _, a := range frags {
		for _, b := range frags {
			for _, c := range frags {
				in := a + b + c
				out := Redact(in)
				if again := Redact(out); again != out {
					t.Fatalf("Redact(%q) = %q, then %q", in, out, again)
				}
			}
		}
	}
}

func TestRedactDelegatedShadowDecodersAndBase64Bypasses(t *testing.T) {
	ghpTail := "0123456789abcdefghijklmnopqrstuvwxyzAB"
	b64GHP := base64.StdEncoding.EncodeToString([]byte("ghp" + "_" + ghpTail))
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
			out := Redact(tc.input)
			if strings.Contains(out, tc.leak) {
				t.Fatalf("Redact(%q) leaked %q in %q", tc.input, tc.leak, out)
			}
			if again := Redact(out); again != out {
				t.Fatalf("Redact not idempotent: got %q, want %q", again, out)
			}
		})
	}
}
