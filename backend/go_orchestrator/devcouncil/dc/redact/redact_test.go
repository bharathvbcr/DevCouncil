package redact

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

func makeFakeDCRedact(t *testing.T, script string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "dcredact")
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

func TestScrubFallbackPatternsAndNoFalsePositives(t *testing.T) {
	// Construct test credentials dynamically so this test file itself does not
	// carry literal secret tokens in source.
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	ghpTok := "ghp_" + strings.Repeat("A1b2C3d4", 4) + "abcd"
	ghPat := "github_pat_" + strings.Repeat("11AbCdEf", 6)
	skKey := "sk-" + strings.Repeat("AbCd1234", 6)
	skAnt := "sk-ant-" + "api03-" + strings.Repeat("xY9z", 6)
	pemHdr := "-----BEGIN " + "RSA PRIVATE KEY-----"
	pemEnd := "-----END " + "RSA PRIVATE KEY-----"
	pemBlock := pemHdr + "\nMIIEpAIBAAKCAQEAtestbody\n" + pemEnd
	pkcs8End := "-----END " + "PRIVATE KEY-----"
	partialPem := "-----BEGIN… (27 chars)\\nMIIEpAIBAAKCAQEApartialbody\\n" + pkcs8End
	partialPemDots := "-----BEGIN... (27 chars)\nMIIEpAIBAAKCAQEApartialdots\n" + pkcs8End
	jwtStd := "ey" + "JhbGciOiJIUzI1NiJ9." + "ey" + "JzdWIiOiIxMjM0NTY3ODkwIn0." + "SynthSig0123456789ab"
	jwtWs := "ey" + "AiYWxnIjogIkhTMjU2IiB9." + "ey" + "IwIjoiYWRtaW4ifQ." + "SynthSig0123456789ab"
	jwtPad := "ey" + "JhbGciOiJSUzI1NiIsImtpZCI6IjEifQ==." + "ey" + "JzdWIiOiIxMjM0NTY3ODkwIn0." + "SynthSig0123456789ab=="
	jweStd := "ey" + "JhbGciOiJSU0EtT0FFUCIsImVuYyI6IkEyNTZHQ00ifQ." +
		"OKOawDo13gRp2ojaHV7LFpZcgV7T6DVZKTyKOMTYUmKoTCVJRgckCL9kiMT03JGe." +
		"48V1_ALb6US04U3b." +
		"5eym8TW_c8SuK0ltJ3rpYIzOeDQz7TALvtu6UG9oMo4vpzs9tX_EFShS8iB7j6ji." +
		"XFBoMYUZodetZdvTiFvSkQ"
	jweDir := "ey" + "JhbGciOiJkaXIiLCJlbmMiOiJBMjU2R0NNIn0.." +
		"48V1_ALb6US04U3b." +
		"5eym8TW_c8SuK0ltJ3rpYIzOeDQz7TALvtu6UG9oMo4vpzs9tX_EFShS8iB7j6ji." +
		"XFBoMYUZodetZdvTiFvSkQ"

	cases := []struct {
		name   string
		input  string
		secret string
		want   string
	}{
		{"aws_key", "key=" + awsKey + " ok", awsKey, "[REDACTED:aws-key]"},
		{"ghp_token", "token: " + ghpTok, ghpTok, "[REDACTED:github-token]"},
		{"github_pat", "pat=" + ghPat, ghPat, "[REDACTED:github-pat]"},
		{"openai_sk", "openai=" + skKey, skKey, "[REDACTED:sk-key]"},
		{"anthropic_sk", "ant=" + skAnt, skAnt, "[REDACTED:anthropic-key]"},
		{"pem_block", "cert:\n" + pemBlock + "\ndone", "MIIEpAIBAAKCAQEAtestbody", "[REDACTED:private-key]"},
		{"pem_header_only", "prefix " + pemHdr + " suffix", pemHdr, "[REDACTED:private-key]"},
		{"pem_partial_block_ellipsis", `{"k":"` + partialPem + `"}`, "MIIEpAIBAAKCAQEApartialbody", "[REDACTED:private-key]"},
		{"pem_partial_block_dots", partialPemDots, "MIIEpAIBAAKCAQEApartialdots", "[REDACTED:private-key]"},
		{"pem_orphaned_footer", "tail " + pkcs8End + " end", pkcs8End, "[REDACTED:private-key]"},
		{"underscore_joined_aws_and_ghp", "pkg/" + awsKey + "_" + ghpTok + ".go", awsKey, "[REDACTED:aws-key]"},
		{"underscore_joined_ghp_part", "pkg/" + awsKey + "_" + ghpTok + ".go", ghpTok, "[REDACTED:github-token]"},
		{"jwt_standard", "Bearer " + jwtStd + ".", jwtStd, "[REDACTED:jwt]"},
		{"jwt_whitespace_and_numeric_key", "token=" + jwtWs + ".json", jwtWs, "[REDACTED:jwt]"},
		{"jwt_padded", "token=" + jwtPad, jwtPad, "[REDACTED:jwt]"},
		{"jwe_5_part", "jwe=" + jweStd, "XFBoMYUZodetZdvTiFvSkQ", "[REDACTED:jwt]"},
		{"jwe_direct_empty_ek", "jwe=" + jweDir, "XFBoMYUZodetZdvTiFvSkQ", "[REDACTED:jwt]"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if !ContainsFallbackSecret(tc.input) {
				t.Fatalf("ContainsFallbackSecret(%q) = false, want true", tc.input)
			}
			got, err := ScrubFallback(tc.input)
			if err != nil {
				t.Fatalf("ScrubFallback error: %v", err)
			}
			if strings.Contains(got, tc.secret) {
				t.Fatalf("ScrubFallback leaked secret %q in %q", tc.secret, got)
			}
			if !strings.Contains(got, tc.want) {
				t.Fatalf("ScrubFallback = %q, want marker %q", got, tc.want)
			}
			if ContainsFallbackSecret(got) {
				t.Fatalf("scrubbed output still triggers ContainsFallbackSecret: %q", got)
			}
		})
	}

	// Normal PR Gate output (40-hex SHAs, paths, markdown, JSON) must not be altered.
	benign := "<!-- devcouncil:pr-gate -->\n- **Commit:** `0123456789abcdef0123456789abcdef01234567`\n- `pkg/disk-manager/task-runner.go:42`\n"
	got, err := ScrubFallback(benign)
	if err != nil {
		t.Fatalf("benign ScrubFallback error: %v", err)
	}
	if got != benign {
		t.Fatalf("benign text altered:\ngot:  %q\nwant: %q", got, benign)
	}
}

func TestScrubFallbackParityNegativeCasesAndSyntaxPreservation(t *testing.T) {
	// Construct all synthetic test secrets dynamically so the test file carries
	// no literal credential tokens.
	googleOAuth := "ya29." + "a0AfH6SMC_" + strings.Repeat("AbCd1234", 4)
	sendgridKey := "SG." + strings.Repeat("aB12cD34eF56gH78iJ90kL", 1) + "." + strings.Repeat("mN12oP34qR56sT78uV90wX12yZ34aB56cD78eF90gH1", 1)
	pypiTok := "pypi-" + "AgEIcHlwaS5vcmc" + strings.Repeat("CjAxMjM0NTY3ODk", 5)
	doTok := "dop_v1_" + strings.Repeat("0123456789abcdef", 4)
	linearTok := "lin_api_" + strings.Repeat("AbCdEf0123456789", 2) + "abcdefgh"
	groqKey := "gsk_" + strings.Repeat("AbCdEf0123456789", 3) + "abcd"
	vaultTok := "hvs." + "CAESIJ" + strings.Repeat("AbCdEf0123456789", 2)
	azureKey := strings.Repeat("AbCdEf0123456789+/aB", 4) + "abcdef=="
	dbPass := "S3cr3tDbP4ss99!"
	assignPass := "SuperSecretPass42!"
	bearerTok := "opaque_bearer_secret_token_987654"
	cookieVal := "session_id=s3cr3tCookieVal99; csrftoken=csrf98765"
	cliPass := "CliSecretPass77!"
	// Leading-whitespace JSON JWT (base64url of ` {"alg":"HS256"}` starts with IHs, not ey/ew).
	jwtLeadWs := "IHsiYWxnIjoiSFMyNTYifQ." + "IHsic3ViIjoiMTIzNDU2Nzg5MCJ9." + "SynthSig0123456789ab"
	// Empty-signature alg:none JWT (`{"alg":"none"}.{"sub":"1234567890"}.`).
	jwtAlgNone := "eyJhbGciOiJub25lIn0." + "eyJzdWIiOiIxMjM0NTY3ODkwIn0."

	// Control cases (already covered, must keep working).
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	ghpTok := "ghp_" + strings.Repeat("A1b2C3d4", 4) + "abcd"
	pemHdr := "-----BEGIN " + "RSA PRIVATE KEY-----"

	cases := []struct {
		name   string
		input  string
		secret string
		marker string
	}{
		// 8 missing vendor token families
		{"google_oauth_ya29", "token=" + googleOAuth, googleOAuth, "[REDACTED:google-oauth-token]"},
		{"sendgrid_sg", "key=" + sendgridKey, sendgridKey, "[REDACTED:sendgrid-key]"},
		{"pypi_token", "token=" + pypiTok, pypiTok, "[REDACTED:pypi-token]"},
		{"digitalocean_dop_v1", "do=" + doTok, doTok, "[REDACTED:digitalocean-token]"},
		{"linear_lin_api", "linear=" + linearTok, linearTok, "[REDACTED:linear-token]"},
		{"groq_gsk", "groq=" + groqKey, groqKey, "[REDACTED:groq-key]"},
		{"vault_hvs", "vault=" + vaultTok, vaultTok, "[REDACTED:vault-token]"},
		{"azure_account_key", "DefaultEndpointsProtocol=https;AccountName=demo;AccountKey=" + azureKey + ";EndpointSuffix=core.windows.net", azureKey, "[REDACTED:azure-account-key]"},
		// 5 contextual secret classes
		{"password_assignment_unquoted", "db_password=" + assignPass + " host=localhost", assignPass, "[REDACTED:credential]"},
		{"password_assignment_json", `{"user":"admin","password":"` + assignPass + `"}`, assignPass, "[REDACTED:credential]"},
		{"postgres_url_password", "postgres://appuser:" + dbPass + "@db.internal:5432/prod?sslmode=require", dbPass, "[REDACTED:url-password]"},
		{"authorization_bearer_header", "Authorization: Bearer " + bearerTok + "\nAccept: application/json", bearerTok, "[REDACTED:auth-header]"},
		{"cookie_header", "Cookie: " + cookieVal + "\nHost: example.com", "s3cr3tCookieVal99", "[REDACTED:cookie]"},
		{"cli_password_flag", "psql --host=db.local --password=" + cliPass + " --dbname=app", cliPass, "[REDACTED:cli-secret]"},
		// 2 non-standard JWT cases
		{"jwt_leading_whitespace", "auth=" + jwtLeadWs, jwtLeadWs, "[REDACTED:jwt]"},
		{"jwt_alg_none_empty_sig", "auth=" + jwtAlgNone, "eyJhbGciOiJub25lIn0", "[REDACTED:jwt]"},
		// 3 control cases
		{"control_aws_key", "aws=" + awsKey, awsKey, "[REDACTED:aws-key]"},
		{"control_github_token", "gh=" + ghpTok, ghpTok, "[REDACTED:github-token]"},
		{"control_pem_header", "pem=" + pemHdr, pemHdr, "[REDACTED:private-key]"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if !ContainsFallbackSecret(tc.input) {
				t.Fatalf("ContainsFallbackSecret(%q) = false, want true", tc.input)
			}
			got, err := ScrubFallback(tc.input)
			if err != nil {
				t.Fatalf("ScrubFallback error: %v", err)
			}
			if strings.Contains(got, tc.secret) {
				t.Fatalf("ScrubFallback leaked secret %q in %q", tc.secret, got)
			}
			if !strings.Contains(got, tc.marker) {
				t.Fatalf("ScrubFallback = %q, want marker %q", got, tc.marker)
			}
			if ContainsFallbackSecret(got) {
				t.Fatalf("scrubbed output still triggers ContainsFallbackSecret (non-convergent): %q", got)
			}
		})
	}

	// Verify JSON syntax preservation when contextual secrets appear inside JSON strings.
	t.Run("json_syntax_preserved", func(t *testing.T) {
		payload := `{"password":"` + assignPass + `","dsn":"postgres://u:` + dbPass + `@host:5432/db","Authorization":"Bearer ` + bearerTok + `","Cookie":"` + cookieVal + `","cmd":"tool --password=` + cliPass + `","jwt":"` + jwtAlgNone + `"}`
		got, err := ScrubFallback(payload)
		if err != nil {
			t.Fatalf("ScrubFallback JSON error: %v", err)
		}
		var doc map[string]string
		if err := json.Unmarshal([]byte(got), &doc); err != nil {
			t.Fatalf("scrubbed JSON invalid (%v): %s", err, got)
		}
		for _, leaked := range []string{assignPass, dbPass, bearerTok, "s3cr3tCookieVal99", cliPass, "eyJhbGciOiJub25lIn0"} {
			if strings.Contains(got, leaked) {
				t.Fatalf("JSON scrubbed output leaked %q: %s", leaked, got)
			}
		}
	})

	// Verify already-redacted dcredact markers and benign placeholders are not altered.
	t.Run("inert_markers_and_placeholders_unchanged", func(t *testing.T) {
		inert := "password=<redacted>\nAuthorization: Bearer <redacted>\nCookie: <redacted>\npostgres://u:<redacted>@host/db\npassword=$DB_PASSWORD\npassword=null\npassword=true\n"
		got, err := ScrubFallback(inert)
		if err != nil {
			t.Fatalf("ScrubFallback inert error: %v", err)
		}
		if got != inert {
			t.Fatalf("inert text altered:\ngot:  %q\nwant: %q", got, inert)
		}
	})
}

func TestClientHealthAndRedactSuccess(t *testing.T) {
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	bin := makeFakeDCRedact(t, `#!/bin/sh
if [ "$1" = "health" ]; then
  printf '%s\n' '{"ok":true,"id":"dcredact","component":"dc-redact","version":"0.2.5","schema_version":1,"limits":{"max_request_bytes":8388608,"max_text_bytes":1048576}}'
  exit 0
fi
if [ "$1" = "redact" ]; then
  cat >/dev/null
  printf '%s\n' '{"ok":true,"id":"dcredact","component":"dc-redact","schema_version":1,"redaction_ran":true,"text":"clean AKIA… (20 chars)","redacted_lines":1,"redacted_spans":1,"kinds":["aws access key id"],"input_bytes":26,"output_bytes":24}'
  exit 0
fi
exit 2
`)
	c := New(bin)
	ctx := context.Background()
	h, err := c.Health(ctx)
	if err != nil {
		t.Fatalf("Health failed: %v", err)
	}
	if h.ID != ComponentID || h.Component != Identity {
		t.Fatalf("unexpected health: %+v", h)
	}

	input := "clean " + awsKey // 26 bytes
	res, err := c.Redact(ctx, input)
	if err != nil {
		t.Fatalf("Redact failed: %v", err)
	}
	if !res.RedactionRan || strings.Contains(res.Text, awsKey) {
		t.Fatalf("unexpected redact result: %+v", res)
	}

	// Defense-in-depth Scrubber combines dcredact + fallback seamlessly.
	scrubber := &Scrubber{Client: c, RequireBinary: true}
	out, err := scrubber.Scrub(ctx, input)
	if err != nil {
		t.Fatalf("Scrubber.Scrub failed: %v", err)
	}
	if strings.Contains(out, awsKey) || !strings.Contains(out, "AKIA… (20 chars)") {
		t.Fatalf("unexpected scrubbed output: %q", out)
	}
}

func TestClientFailClosedOnErrors(t *testing.T) {
	ctx := context.Background()

	t.Run("redaction_ran_false", func(t *testing.T) {
		bin := makeFakeDCRedact(t, `#!/bin/sh
cat >/dev/null
printf '%s\n' '{"ok":true,"id":"dcredact","component":"dc-redact","schema_version":1,"redaction_ran":false,"text":"raw","redacted_lines":0,"redacted_spans":0,"kinds":[],"input_bytes":3,"output_bytes":3}'
`)
		scrubber := &Scrubber{Client: New(bin), RequireBinary: true}
		out, err := scrubber.Scrub(ctx, "raw")
		if err == nil || out != "" {
			t.Fatalf("expected fail-closed error, got out=%q err=%v", out, err)
		}
	})

	t.Run("crash_exit_1", func(t *testing.T) {
		bin := makeFakeDCRedact(t, `#!/bin/sh
echo "boom" >&2
exit 1
`)
		scrubber := &Scrubber{Client: New(bin), RequireBinary: true}
		out, err := scrubber.Scrub(ctx, "hello")
		if err == nil || out != "" {
			t.Fatalf("expected fail-closed error on crash, got out=%q err=%v", out, err)
		}
	})

	t.Run("ok_false", func(t *testing.T) {
		bin := makeFakeDCRedact(t, `#!/bin/sh
cat >/dev/null
printf '%s\n' '{"ok":false,"redaction_ran":false,"error":"redaction did not converge"}'
exit 2
`)
		out, err := (&Scrubber{Client: New(bin)}).Scrub(ctx, "hello")
		if err == nil || out != "" {
			t.Fatalf("expected fail-closed error on ok=false, got out=%q err=%v", out, err)
		}
	})

	t.Run("timeout", func(t *testing.T) {
		bin := makeFakeDCRedact(t, `#!/bin/sh
sleep 5
`)
		c := New(bin)
		c.Timeout = 100 * time.Millisecond
		out, err := (&Scrubber{Client: c, RequireBinary: true}).Scrub(ctx, "hello")
		if err == nil || out != "" {
			t.Fatalf("expected fail-closed timeout error, got out=%q err=%v", out, err)
		}
	})

	t.Run("require_binary_nil_client", func(t *testing.T) {
		out, err := (&Scrubber{RequireBinary: true}).Scrub(ctx, "hello")
		if !errors.Is(err, ErrNoBinary) || out != "" {
			t.Fatalf("expected ErrNoBinary, got out=%q err=%v", out, err)
		}
	})

	t.Run("oversize_input", func(t *testing.T) {
		c := New("/nonexistent/dcredact")
		huge := strings.Repeat("a", MaxTextBytes+1)
		if _, err := c.Redact(ctx, huge); err == nil {
			t.Fatal("expected oversize input error")
		}
	})
}

func TestResolveOutsideRefusesRepoLocalBinary(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo := t.TempDir()
	if err := os.MkdirAll(filepath.Join(repo, ".git"), 0o755); err != nil {
		t.Fatal(err)
	}
	insideBin := filepath.Join(repo, "dcredact")
	if err := os.WriteFile(insideBin, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}

	// Explicit path inside repo must be refused.
	if _, err := ResolveOutside(repo, insideBin); !errors.Is(err, proc.ErrRepositoryLocal) {
		t.Fatalf("expected ErrRepositoryLocal for explicit repo-local binary, got %v", err)
	}

	// PATH pointing at repo must also be refused by LookPath / ResolveOutside.
	t.Setenv("PATH", repo+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv(BinaryEnv, "")
	if _, err := LookPath(repo); !errors.Is(err, proc.ErrRepositoryLocal) {
		t.Fatalf("expected ErrRepositoryLocal from LookPath, got %v", err)
	}
	if _, err := ResolveOutside(repo, ""); !errors.Is(err, proc.ErrRepositoryLocal) {
		t.Fatalf("expected ErrRepositoryLocal from ResolveOutside, got %v", err)
	}
}

func TestRealDCRedactBinaryInterop(t *testing.T) {
	// Locate built rust/target/debug/dcredact relative to this package.
	candidate := filepath.Join("..", "..", "..", "..", "..", "rust", "target", "debug", "dcredact")
	if runtime.GOOS == "windows" {
		candidate += ".exe"
	}
	abs, err := filepath.Abs(candidate)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(abs); err != nil {
		t.Skipf("real dcredact binary not built at %s: %v", abs, err)
	}

	c := New(abs)
	ctx := context.Background()
	h, err := c.Health(ctx)
	if err != nil {
		t.Fatalf("real dcredact Health failed: %v", err)
	}
	if !h.OK || h.ID != ComponentID || h.Component != Identity || h.SchemaVersion == nil || *h.SchemaVersion != SchemaVersion {
		t.Fatalf("unexpected real health reply: %+v", h)
	}

	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	ghpTok := "ghp_" + strings.Repeat("A1b2C3d4", 4) + "abcd"
	pemHdr := "-----BEGIN " + "RSA PRIVATE KEY-----"
	sample := "path: " + awsKey + "\ntoken: " + ghpTok + "\nkey: " + pemHdr + "\n"

	res, err := c.Redact(ctx, sample)
	if err != nil {
		t.Fatalf("real dcredact Redact failed: %v", err)
	}
	if !res.RedactionRan || res.RedactedSpans < 3 {
		t.Fatalf("expected >=3 redacted spans, got %+v", res)
	}
	for _, secret := range []string{awsKey, ghpTok, pemHdr} {
		if strings.Contains(res.Text, secret) {
			t.Fatalf("real dcredact leaked %q in %q", secret, res.Text)
		}
	}

	// Verify Scrubber (dcredact + fallback defense in depth) succeeds cleanly.
	scrubbed, err := (&Scrubber{Client: c, RequireBinary: true}).Scrub(ctx, sample)
	if err != nil {
		t.Fatalf("Scrubber with real dcredact failed: %v", err)
	}
	for _, secret := range []string{awsKey, ghpTok, pemHdr} {
		if strings.Contains(scrubbed, secret) {
			t.Fatalf("Scrubber leaked %q in %q", secret, scrubbed)
		}
	}

	// Verify JSON, Markdown, and SARIF payloads with single-line, JSON-escaped,
	// truncated, and multiline-inline PEM private keys redact cleanly while
	// preserving document syntax.
	ecHdr := "-----BEGIN " + "EC PRIVATE KEY-----"
	ecEnd := "-----END " + "EC PRIVATE KEY-----"
	rsaEnd := "-----END " + "RSA PRIVATE KEY-----"
	body1 := "MHcCAQEEIGoInteropSecretBody0123456789abcdef=="
	body2 := "MIIEowIBAAKCAQEAGoInteropSecondLineBody98765=="
	scrubber := &Scrubber{Client: c, RequireBinary: true}

	t.Run("json_service_account_escaped_pem", func(t *testing.T) {
		payload := `{"type":"service_account","private_key":"` + ecHdr + `\n` + body1 + `\n` + ecEnd + `\n","client_email":"sa@example.iam.gserviceaccount.com"}`
		got, err := scrubber.Scrub(ctx, payload)
		if err != nil {
			t.Fatalf("Scrub failed: %v", err)
		}
		for _, leaked := range []string{body1, ecEnd} {
			if strings.Contains(got, leaked) {
				t.Fatalf("leaked %q in %q", leaked, got)
			}
		}
		var doc map[string]string
		if err := json.Unmarshal([]byte(got), &doc); err != nil {
			t.Fatalf("scrubbed JSON invalid (%v): %s", err, got)
		}
		if doc["client_email"] != "sa@example.iam.gserviceaccount.com" {
			t.Fatalf("adjacent JSON field altered: %+v", doc)
		}
	})

	t.Run("json_truncated_pem_preserves_syntax", func(t *testing.T) {
		payload := `{"private_key":"` + ecHdr + `\n` + body1 + `","client_email":"sa@example.iam.gserviceaccount.com"}`
		got, err := scrubber.Scrub(ctx, payload)
		if err != nil {
			t.Fatalf("Scrub failed: %v", err)
		}
		if strings.Contains(got, body1) {
			t.Fatalf("leaked body in %q", got)
		}
		var doc map[string]string
		if err := json.Unmarshal([]byte(got), &doc); err != nil {
			t.Fatalf("scrubbed truncated JSON invalid (%v): %s", err, got)
		}
		if doc["client_email"] != "sa@example.iam.gserviceaccount.com" {
			t.Fatalf("adjacent JSON field altered: %+v", doc)
		}
	})

	t.Run("markdown_inline_and_multiline_inline_pem", func(t *testing.T) {
		payload := "<!-- devcouncil:pr-gate -->\n- Inline: `" + ecHdr + " " + body1 + " " + ecEnd + "`\n- Multiline:\n" + pemHdr + " " + body1 + "\n" + body2 + "\n" + rsaEnd + "\n- Done\n"
		got, err := scrubber.Scrub(ctx, payload)
		if err != nil {
			t.Fatalf("Scrub failed: %v", err)
		}
		for _, leaked := range []string{body1, body2, ecEnd, rsaEnd} {
			if strings.Contains(got, leaked) {
				t.Fatalf("leaked %q in %q", leaked, got)
			}
		}
		if !strings.HasPrefix(got, "<!-- devcouncil:pr-gate -->\n") || !strings.HasSuffix(got, "\n- Done\n") {
			t.Fatalf("markdown framing damaged: %q", got)
		}
	})

	t.Run("sarif_escaped_pem_preserves_json", func(t *testing.T) {
		payload := `{"version":"2.1.0","runs":[{"results":[{"ruleId":"secret","message":{"text":"Found key: ` + ecHdr + `\n` + body1 + `\n` + ecEnd + `"}}]}]}`
		got, err := scrubber.Scrub(ctx, payload)
		if err != nil {
			t.Fatalf("Scrub failed: %v", err)
		}
		for _, leaked := range []string{body1, ecEnd} {
			if strings.Contains(got, leaked) {
				t.Fatalf("leaked %q in %q", leaked, got)
			}
		}
		var sarif map[string]any
		if err := json.Unmarshal([]byte(got), &sarif); err != nil {
			t.Fatalf("scrubbed SARIF JSON invalid (%v): %s", err, got)
		}
		if sarif["version"] != "2.1.0" {
			t.Fatalf("SARIF version altered: %+v", sarif)
		}
	})
}
