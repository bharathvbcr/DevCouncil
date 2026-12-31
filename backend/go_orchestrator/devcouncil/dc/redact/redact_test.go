package redact

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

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

// dcredact and the fallback do not know the same secrets, so what one takes out
// can uncover a secret that only the other knows.
func TestScrubRepeatsUntilNothingChanges(t *testing.T) {
	const reply = `
size() { bare=${1#?}; printf '%b' "${bare%?}" | wc -c | tr -d ' '; }
printf '{"ok":true,"id":"dcredact","component":"dc-redact","schema_version":1,"redaction_ran":true,"input_bytes":%d,"output_bytes":%d,"text":%s}' "$(size "$in")" "$(size "$out")" "$out"
`
	const start = "#!/bin/sh\necho run >> \"$0.runs\"\nin=$(sed -e 's/^{\"text\"://' -e 's/}$//')\n"
	runs := func(bin string) int {
		raw, err := os.ReadFile(bin + ".runs")
		if err != nil {
			t.Fatal(err)
		}
		return strings.Count(string(raw), "run")
	}
	pemEnd := "-----END " + "RSA PRIVATE KEY-----"

	// It misses a key that directly follows a PEM line, as dcredact once did.
	bin := makeFakeDCRedact(t, start+`out=$(printf '%s' "$in" | sed -e '/-----END/!s/token=[a-z0-9]*/token=masked/')`+reply)
	for text, want := range map[string]struct {
		hidden string
		runs   int
	}{
		pemEnd + "--" + "token=abcdef123": {"abcdef123", 2},
		"token=abcdef123":                 {"abcdef123", 1},
		"nothing to hide":                 {"RSA", 1},
	} {
		_ = os.Remove(bin + ".runs")
		out, err := (&Scrubber{Client: New(bin), RequireBinary: true}).Scrub(t.Context(), text)
		if err != nil || out == "" || strings.Contains(out, want.hidden) || runs(bin) != want.runs {
			t.Errorf("%q: got %q, %v after %d runs, want %d", text, out, err, runs(bin), want.runs)
		}
	}

	// Two that mask each other's marker have settled when a pass gives back the
	// text it was given.
	bin = makeFakeDCRedact(t, start+`out=$(printf '%s' "$in" | sed -e 's/password=[^ "]*/password=masked0value/')`+reply)
	out, err := (&Scrubber{Client: New(bin), RequireBinary: true}).Scrub(t.Context(), "password=hunter2xyz")
	if err != nil || !strings.Contains(out, "password=[REDACTED") || runs(bin) != 2 {
		t.Errorf("masks each other's marker: got %q, %v after %d runs", out, err, runs(bin))
	}

	// This one puts a secret back every time, next to a longer text.
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	bin = makeFakeDCRedact(t, start+"out=$(printf '%s' \"$in\" | sed -e 's/\"$/ "+awsKey+"\"/')\n"+reply)
	out, err = (&Scrubber{Client: New(bin), RequireBinary: true}).Scrub(t.Context(), "x")
	if err == nil || out != "" || strings.Contains(err.Error(), awsKey) || runs(bin) != maxScrubPasses {
		t.Errorf("never settles: got %q, %v after %d runs", out, err, runs(bin))
	}

	// All the passes together get the time that one run may take.
	bin = makeFakeDCRedact(t, start+"sleep 0.6\nout=$(printf '%s' \"$in\" | sed -e 's/\"$/ "+awsKey+"\"/')\n"+reply)
	client := New(bin)
	client.Timeout = time.Second
	out, err = (&Scrubber{Client: client, RequireBinary: true}).Scrub(t.Context(), "x")
	if err == nil || out != "" || !strings.Contains(err.Error(), "timed out") {
		t.Errorf("slow: got %q, %v", out, err)
	}
}

// Redaction can make a text longer than dcredact takes at once.
func TestScrubGoesOnWhenRedactionLengthensTheText(t *testing.T) {
	python, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 required for fake dcredact script")
	}
	// It knows one secret of its own, but misses it right after a PEM line.
	bin := makeFakeDCRedact(t, "#!/bin/sh\nexec "+python+` -c '
import json, re, sys
t = json.loads(sys.stdin.read())["text"]
n = len(t.encode("utf-8"))
if n > 1048576:
    sys.exit(3)
out = re.sub(r"(?<!KEY-----)zebra: \d+", "zebra: ...", t)
open("'"$0"'.runs", "a").write("run\n")
print(json.dumps({"ok": True, "id": "dcredact", "component": "dc-redact", "schema_version": 1, "redaction_ran": True,
    "text": out, "input_bytes": n, "output_bytes": len(out.encode("utf-8"))}))
'`)
	scrubber := &Scrubber{Client: New(bin), RequireBinary: true}
	scrubber.Client.Timeout = time.Minute
	const secret, own = "hunter2secret", "zebra: 1234567"
	// Every password gets longer, and with the PEM line gone the other can be seen.
	dirtyText := strings.Repeat("password="+secret+" ", 20) + "-----END " + "RSA PRIVATE KEY-----" + own

	for _, tc := range []struct{ count, size, dirty, maxRuns int }{{20_000, 40, 3, 8}, {4_000, 400, 30, 12}} {
		texts := make([]string, tc.count)
		for i := range texts {
			texts[i] = strings.Repeat("é", tc.size/2)
			if i%(tc.count/tc.dirty) == 0 {
				texts[i] = dirtyText
			}
		}
		before := slices.Clone(texts)
		_ = os.Remove(bin + ".runs")
		if err := scrubber.ScrubStructured(t.Context(), &texts, StructuredOptions{}); err != nil {
			t.Errorf("%d strings of %d bytes: %v", tc.count, tc.size, err)
			continue
		}
		for i, text := range texts {
			if dirty := i%(tc.count/tc.dirty) == 0; strings.Contains(text, secret) || strings.Contains(text, "1234567") || dirty == (text == before[i]) {
				t.Fatalf("string %d is now %q", i, text)
			}
		}
		if raw, err := os.ReadFile(bin + ".runs"); err != nil || strings.Count(string(raw), "run") > tc.maxRuns {
			t.Errorf("%d strings of %d bytes: %v, %d runs, want at most %d", tc.count, tc.size, err, strings.Count(string(raw), "run"), tc.maxRuns)
		}
	}

	for name, sep := range map[string]string{"lines": "\n", "one line": " ", "JSON": "\",\""} {
		var b strings.Builder
		for i := 0; b.Len() < MaxTextBytes-600; i++ {
			if i%200 == 0 {
				b.WriteString(sep + dirtyText)
			}
			b.WriteString(sep + strings.Repeat("a", 30))
		}
		out, err := scrubber.Scrub(t.Context(), b.String())
		if err != nil || len(out) <= MaxTextBytes || strings.Contains(out, secret) || strings.Contains(out, "1234567") {
			t.Errorf("%s: %v, %d bytes, left a secret = %v", name, err, len(out), strings.Contains(out, secret) || strings.Contains(out, "1234567"))
		}
		if got, want := strings.Count(out, strings.Repeat("a", 30)), strings.Count(b.String(), strings.Repeat("a", 30)); got != want || !utf8.ValidString(out) {
			t.Errorf("%s: %d of %d other pieces are left", name, got, want)
		}
	}

	// A cut between the name and the value of a secret, and one inside a character.
	split := strings.Repeat("a", MaxTextBytes-7) + " " + own
	if out, err := scrubber.Client.redactPieces(t.Context(), split); err != nil || strings.Contains(out, "1234567") {
		t.Errorf("cut through a secret: %v, ends %q", err, out[max(len(out)-20, 0):])
	}
	split = "a" + strings.Repeat("é", MaxTextBytes/2+10)
	if out, err := scrubber.Client.redactPieces(t.Context(), split); err != nil || out != split {
		t.Errorf("cut inside a character: %v, %d bytes, want %d", err, len(out), len(split))
	}

	// The limit still holds for what a caller passes in.
	if out, err := scrubber.Scrub(t.Context(), strings.Repeat("a", MaxTextBytes+1)); err == nil || out != "" {
		t.Errorf("oversized input: %d bytes, %v", len(out), err)
	}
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

func TestResolveStrict(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo := t.TempDir()
	if err := os.MkdirAll(filepath.Join(repo, ".git"), 0o755); err != nil {
		t.Fatal(err)
	}
	emptyHome := t.TempDir()
	emptyPath := t.TempDir()

	t.Run("fails_closed_when_missing_by_default", func(t *testing.T) {
		t.Setenv("PATH", emptyPath)
		t.Setenv("HOME", emptyHome)
		t.Setenv("USERPROFILE", emptyHome)
		t.Setenv(BinaryEnv, "")

		scrubber, err := ResolveStrict(StrictOptions{Root: repo})
		if !errors.Is(err, exec.ErrNotFound) || scrubber != nil {
			t.Fatalf("expected ErrNotFound and nil scrubber, got scrubber=%+v err=%v", scrubber, err)
		}
	})

	t.Run("allows_local_fallback_only_when_explicitly_enabled", func(t *testing.T) {
		t.Setenv("PATH", emptyPath)
		t.Setenv("HOME", emptyHome)
		t.Setenv("USERPROFILE", emptyHome)
		t.Setenv(BinaryEnv, "")

		scrubber, err := ResolveStrict(StrictOptions{
			Root:               repo,
			AllowLocalFallback: true,
		})
		if err != nil {
			t.Fatalf("expected fallback scrubber, got err=%v", err)
		}
		if scrubber == nil || scrubber.Client != nil || scrubber.RequireBinary {
			t.Fatalf("unexpected fallback scrubber: %+v", scrubber)
		}
	})

	t.Run("fails_closed_on_explicit_missing_even_with_local_fallback", func(t *testing.T) {
		t.Setenv("PATH", emptyPath)
		t.Setenv("HOME", emptyHome)
		t.Setenv(BinaryEnv, "")

		_, err := ResolveStrict(StrictOptions{
			Root:               repo,
			ExplicitPath:       filepath.Join(t.TempDir(), "missing-dcredact"),
			AllowLocalFallback: true,
		})
		if err == nil {
			t.Fatal("expected error for missing ExplicitPath even with AllowLocalFallback=true")
		}
	})

	t.Run("fails_closed_on_repo_local_even_with_local_fallback", func(t *testing.T) {
		insideBin := filepath.Join(repo, "dcredact")
		if err := os.WriteFile(insideBin, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
			t.Fatal(err)
		}
		t.Setenv("PATH", repo)
		t.Setenv("HOME", emptyHome)
		t.Setenv(BinaryEnv, "")

		_, err := ResolveStrict(StrictOptions{
			Root:               repo,
			AllowLocalFallback: true,
		})
		if !errors.Is(err, proc.ErrRepositoryLocal) {
			t.Fatalf("expected ErrRepositoryLocal, got %v", err)
		}
	})

	t.Run("enforces_extra_untrusted_roots", func(t *testing.T) {
		workspace := t.TempDir()
		wsBin := filepath.Join(workspace, "dcredact")
		if err := os.WriteFile(wsBin, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
			t.Fatal(err)
		}
		_, err := ResolveStrict(StrictOptions{
			Root:                repo,
			ExplicitPath:        wsBin,
			ExtraUntrustedRoots: []string{workspace},
		})
		if !errors.Is(err, proc.ErrRepositoryLocal) {
			t.Fatalf("expected ErrRepositoryLocal for binary inside ExtraUntrustedRoots, got %v", err)
		}
	})

	t.Run("resolves_external_binary_with_require_binary", func(t *testing.T) {
		extDir := t.TempDir()
		extBin := filepath.Join(extDir, "dcredact")
		if err := os.WriteFile(extBin, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
			t.Fatal(err)
		}
		scrubber, err := ResolveStrict(StrictOptions{
			Root:         repo,
			ExplicitPath: extBin,
		})
		if err != nil {
			t.Fatalf("ResolveStrict failed: %v", err)
		}
		if scrubber == nil || scrubber.Client == nil || !scrubber.RequireBinary {
			t.Fatalf("expected strict scrubber with Client and RequireBinary=true, got %+v", scrubber)
		}
	})
}

func TestScrubStructured(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	pyPath, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 required for fake dcredact script")
	}

	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	ghpTok := "ghp_" + "1234567890abcdefghij1234567890abcdef"
	customSecret := "CUSTOM_SECRET_TOKEN_987654321"
	headSHA := "0123456789abcdef0123456789abcdef01234567"
	sigVal := "ed25519:" + customSecret // allowlisted field must NOT be touched even if it matches a rule

	type nestedItem struct {
		Message string `json:"message"`
		Quote   string `json:"quote,omitempty"`
	}
	type payload struct {
		Schema               string            `json:"schema"`
		HeadSHA              string            `json:"head_sha"`
		Signature            string            `json:"signature"`
		LappiFirstPassSHA256 string            `json:"lappi_first_pass_sha256"`
		Summary              string            `json:"summary"`
		MaxSpendNanoUSD      int64             `json:"max_spend_nano_usd"`
		Items                []nestedItem      `json:"items"`
		Tags                 []string          `json:"tags"`
		Meta                 map[string]string `json:"meta"`
	}

	// Fake dcredact that replaces customSecret, counts invocations, and obeys the JSON wire contract.
	countFile := filepath.Join(t.TempDir(), "invocations.log")
	fakeBin := makeFakeDCRedact(t, "#!/bin/sh\necho 1 >> "+countFile+"\nexec "+pyPath+` -c '
import json, sys
req = json.loads(sys.stdin.read())
t = req["text"]
out = t.replace("`+customSecret+`", "[REDACTED:custom]")
print(json.dumps({
    "ok": True,
    "id": "dcredact",
    "component": "dc-redact",
    "schema_version": 1,
    "redaction_ran": True,
    "text": out,
    "redacted_lines": 1,
    "redacted_spans": 1,
    "kinds": ["custom"],
    "input_bytes": len(t.encode("utf-8")),
    "output_bytes": len(out.encode("utf-8")),
}))
'`)

	ctx := context.Background()
	scrubber := &Scrubber{Client: New(fakeBin), RequireBinary: true}

	t.Run("redacts_nested_fields_preserves_allowlist_and_batches_subprocess", func(t *testing.T) {
		if _, ok := DefaultAllowFields()["lappi_first_pass_sha256"]; !ok {
			t.Fatalf("DefaultAllowFields() missing lappi_first_pass_sha256")
		}
		lappiHash := "sha256:" + strings.Repeat("ab", 32)
		p := payload{
			Schema:               "devcouncil.test/v1",
			HeadSHA:              headSHA,
			Signature:            sigVal,
			LappiFirstPassSHA256: lappiHash,
			Summary:              "Found " + awsKey + " and " + customSecret,
			MaxSpendNanoUSD:      5_000_000_000_123,
			Items: []nestedItem{
				{Message: "token=" + ghpTok, Quote: "nested " + customSecret},
				{Message: "clean text"},
			},
			Tags: []string{"tag-" + customSecret, "safe"},
			Meta: map[string]string{
				"note":     "secret=" + customSecret,
				"base_sha": headSHA,
			},
		}

		if err := scrubber.ScrubStructured(ctx, &p, StructuredOptions{}); err != nil {
			t.Fatalf("ScrubStructured failed: %v", err)
		}

		// Allowlisted fields and int64 precision must be preserved verbatim.
		if p.Schema != "devcouncil.test/v1" {
			t.Fatalf("schema altered: %q", p.Schema)
		}
		if p.HeadSHA != headSHA {
			t.Fatalf("head_sha altered: %q", p.HeadSHA)
		}
		if p.Signature != sigVal {
			t.Fatalf("allowlisted signature was scrubbed: %q", p.Signature)
		}
		if p.LappiFirstPassSHA256 != lappiHash {
			t.Fatalf("allowlisted lappi_first_pass_sha256 was scrubbed: %q", p.LappiFirstPassSHA256)
		}
		if p.Meta["base_sha"] != headSHA {
			t.Fatalf("nested allowlisted base_sha altered: %q", p.Meta["base_sha"])
		}
		if p.MaxSpendNanoUSD != 5_000_000_000_123 {
			t.Fatalf("int64 precision lost: got %d", p.MaxSpendNanoUSD)
		}

		// Non-allowlisted nested strings must be scrubbed by both dcredact and fallback.
		for _, field := range []string{p.Summary, p.Items[0].Message, p.Items[0].Quote, p.Tags[0], p.Meta["note"]} {
			for _, secret := range []string{awsKey, ghpTok, customSecret} {
				if strings.Contains(field, secret) {
					t.Fatalf("leaked %q in scrubbed field %q", secret, field)
				}
			}
		}
		if p.Items[1].Message != "clean text" || p.Tags[1] != "safe" {
			t.Fatalf("benign fields altered: items=%+v tags=%+v", p.Items, p.Tags)
		}

		// All strings go to dcredact in one batch: once, and once more because the
		// fallback changed the result.
		rawCount, err := os.ReadFile(countFile)
		if err != nil {
			t.Fatalf("read count file: %v", err)
		}
		lines := strings.Split(strings.TrimSpace(string(rawCount)), "\n")
		if len(lines) != 2 {
			t.Fatalf("expected 2 batched dcredact invocations, got %d", len(lines))
		}
	})

	t.Run("a_digest_field_keeps_a_digest_and_nothing_else", func(t *testing.T) {
		sha1, sha256 := strings.Repeat("0a", 20), strings.Repeat("1b", 32)
		type cases struct{ keeps, scrubs []string }
		values := map[string]cases{}
		for _, name := range []string{"base_sha", "head_sha", "merge_base_sha", "reviewed_head_sha", "incremental_from_sha", "commit_sha"} {
			values[name] = cases{
				keeps:  []string{sha1, sha256, strings.ToUpper(sha1)},
				scrubs: []string{customSecret, "sha256:" + customSecret, sha1 + customSecret, sha1 + "\n" + customSecret, ghpTok},
			}
		}
		for _, name := range []string{"sha256", "criterion_sha256", "pr_gate_sha256", "lappi_first_pass_sha256", "learnings_sha256", "rubric_sha256"} {
			values[name] = cases{
				keeps:  []string{sha256, "sha256:" + sha256},
				scrubs: []string{customSecret, "sha256:" + customSecret, sha256 + customSecret, "sha256:" + sha256 + "\n" + customSecret, awsKey},
			}
		}
		payload := map[string]any{}
		for name, want := range values {
			var fields []any
			for _, v := range append(slices.Clone(want.keeps), want.scrubs...) {
				fields = append(fields, map[string]any{name: v})
			}
			payload[name+"_values"] = fields
			payload[name] = []any{want.keeps[0], customSecret}
		}
		if err := scrubber.ScrubStructured(ctx, &payload, StructuredOptions{}); err != nil {
			t.Fatal(err)
		}
		for name, want := range values {
			for i, field := range payload[name+"_values"].([]any) {
				got := field.(map[string]any)[name].(string)
				if i < len(want.keeps) {
					if got != want.keeps[i] {
						t.Errorf("%s: the digest %q became %q", name, want.keeps[i], got)
					}
					continue
				}
				for _, secret := range []string{customSecret, awsKey, ghpTok} {
					if strings.Contains(got, secret) {
						t.Errorf("%s: %q was left as it is", name, got)
					}
				}
			}
			if got := payload[name].([]any); got[0] != want.keeps[0] || got[1] == customSecret {
				t.Errorf("%s: a list of values became %v", name, got)
			}
		}
	})

	t.Run("fails_closed_on_subprocess_error_without_mutating_target", func(t *testing.T) {
		crashBin := makeFakeDCRedact(t, "#!/bin/sh\necho boom >&2\nexit 1\n")
		badScrubber := &Scrubber{Client: New(crashBin), RequireBinary: true}
		p := payload{
			Schema:  "devcouncil.test/v1",
			Summary: "raw " + awsKey,
		}
		err := badScrubber.ScrubStructured(ctx, &p, StructuredOptions{})
		if err == nil {
			t.Fatal("expected fail-closed error on crashing dcredact")
		}
		if p.Summary != "raw "+awsKey {
			t.Fatalf("target mutated on error: %q", p.Summary)
		}
	})

	t.Run("fails_closed_when_require_binary_and_nil_client", func(t *testing.T) {
		strictNil := &Scrubber{RequireBinary: true}
		p := payload{HeadSHA: headSHA} // only allowlisted fields, still must fail closed
		err := strictNil.ScrubStructured(ctx, &p, StructuredOptions{})
		if !errors.Is(err, ErrNoBinary) {
			t.Fatalf("expected ErrNoBinary, got %v", err)
		}
	})

	t.Run("rejects_non_pointer_target", func(t *testing.T) {
		if err := scrubber.ScrubStructured(ctx, payload{Summary: "x"}, StructuredOptions{}); err == nil {
			t.Fatal("expected error for non-pointer target")
		}
	})
}

func TestScrubFallbackEncodedAndSevenVendorFamilies(t *testing.T) {
	urlEncodedOpenAI := "https://api.example.com/v1?key=" + "sk" + "%2D" + "proj" + "%2D" + "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"
	jsonEscapedGitHub := `{"token":"` + "ghp" + `\u005f` + "0123456789abcdefghijklmnopqrstuvwxyzAB" + `"}`
	composedJSONURL := `{"url":"https://api.example.com/v1?k=` + "sk" + `\u00252D` + "proj" + `\u00252D` + "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm" + `"}`
	doubleURLEncoded := "https://api.example.com/v1?k=" + "sk" + "%252D" + "proj" + "%252D" + "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm"
	vaultTok := "hvs." + "CAESIJAbCdEf0123456789AbCdEf0123456789"
	pscaleTok := "pscale_tkn_" + "AbCdEf0123456789GhIjKl0123456789MnOpQrStUv"
	dopplerTok := "dp.st.prd." + "AbCdEf0123456789GhIjKl0123456789MnOpQrSt"
	mailgunKey := "key-" + "0123456789abcdef0123456789abcdef"
	twilioKey := "SK" + "0123456789abcdef0123456789abcdef"
	discordTok := "MTIzNDU2Nzg5MDEyMzQ1Njc4" + "." + "GhIjKl" + "." + "MnOpQrStUvWxYz0123456789abcdefg"
	telegramTok := "123456789" + ":" + "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawX"

	cases := []struct {
		name   string
		input  string
		secret string
		marker string
	}{
		{"url_encoded_openai", urlEncodedOpenAI, "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm", "[REDACTED:openai-key]"},
		{"json_escaped_github", jsonEscapedGitHub, "0123456789abcdefghijklmnopqrstuvwxyzAB", "[REDACTED:github-token]"},
		{"composed_json_url_openai", composedJSONURL, "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm", "[REDACTED:openai-key]"},
		{"double_url_encoded_openai", doubleURLEncoded, "Fx7Qa9Lm2Zt4Wc8Rk3Vn6Yb1Hd5Gj0PsFx7Qa9Lm", "[REDACTED:openai-key]"},
		{"vault_hvs", "VAULT=" + vaultTok, vaultTok, "[REDACTED:vault-token]"},
		{"planetscale", "PSCALE=" + pscaleTok, pscaleTok, "[REDACTED:planetscale-token]"},
		{"doppler", "DOPPLER=" + dopplerTok, dopplerTok, "[REDACTED:doppler-token]"},
		{"mailgun", "MAILGUN=" + mailgunKey, mailgunKey, "[REDACTED:mailgun-key]"},
		{"twilio", "https://api.twilio.com/Accounts/" + twilioKey + "/Messages", twilioKey, "[REDACTED:twilio-key]"},
		{"discord", "DISCORD=" + discordTok, discordTok, "[REDACTED:discord-token]"},
		{"telegram_url", "https://api.telegram.org/bot" + telegramTok + "/getMe", telegramTok, "[REDACTED:telegram-token]"},
		{"telegram_bare", "TG=" + telegramTok, telegramTok, "[REDACTED:telegram-token]"},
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
				t.Fatalf("ScrubFallback leaked %q in %q", tc.secret, got)
			}
			if !strings.Contains(got, tc.marker) {
				t.Fatalf("ScrubFallback = %q, want marker %q", got, tc.marker)
			}
			if ContainsFallbackSecret(got) {
				t.Fatalf("scrubbed output still triggers ContainsFallbackSecret: %q", got)
			}
		})
	}

	// Verify JSON syntax is preserved when scrubbing JSON-escaped and composed tokens.
	for _, payload := range []string{jsonEscapedGitHub, composedJSONURL} {
		got, err := ScrubFallback(payload)
		if err != nil {
			t.Fatalf("ScrubFallback JSON error: %v", err)
		}
		var doc map[string]string
		if err := json.Unmarshal([]byte(got), &doc); err != nil {
			t.Fatalf("scrubbed JSON invalid (%v): %s", err, got)
		}
	}

	// Verify benign strings, hashes, and ordinary URLs are not altered.
	benign := []string{
		"commit 0123456789abcdef0123456789abcdef01234567",
		"md5=0123456789abcdef0123456789abcdef",
		"key-management-service-configuration-helper",
		"key-0123456789abcdef0123456789abcdef0000",
		"MASK0123456789abcdef0123456789abcdef",
		"SK0123456789abcdef0123456789abcdef00",
		"https://example.com/search?q=hello%20world&sort=asc%2Ddesc",
		`{"greeting":"hello\u0020world","note":"plain\u005ftext"}`,
		"MyVeryLongModuleNameHere.Helper.SomeVeryLongImplementationClassName",
		"1700000000:all_lowercase_log_identifier_35char",
		"hvs.short",
		"pscale_tkn_short",
		"dp.st.short",
	}
	for _, line := range benign {
		if ContainsFallbackSecret(line) {
			t.Fatalf("false positive ContainsFallbackSecret(%q)", line)
		}
		got, err := ScrubFallback(line)
		if err != nil {
			t.Fatalf("ScrubFallback(%q) error: %v", line, err)
		}
		if got != line {
			t.Fatalf("benign line altered:\ngot:  %q\nwant: %q", got, line)
		}
	}
}
