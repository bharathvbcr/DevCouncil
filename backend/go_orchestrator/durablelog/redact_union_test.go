package durablelog

import (
	"path/filepath"
	"regexp"
	"strings"
	"testing"
	"time"
)

// redactWithoutLogRules is the shared scrubber plus the key-value rule, with
// none of the log-only rules. Those rules may only remove more than this.
func redactWithoutLogRules(t *testing.T, s string) string {
	t.Helper()
	scrubbed, err := scrubSecrets(s)
	if err != nil {
		return redacted
	}
	re := genericKVRule()
	return re.ReplaceAllStringFunc(scrubbed, func(m string) string {
		if sub := re.FindStringSubmatch(m); sub != nil && isTokenCount(sub) {
			return m
		}
		return re.ReplaceAllString(m, "${1}"+redacted)
	})
}

var anyMarker = regexp.MustCompile(`\[REDACTED[^\]]*\]`)

// onlyRemoves reports whether out, markers aside, is base with text taken out.
func onlyRemoves(base, out string) bool {
	base, out = anyMarker.ReplaceAllString(base, ""), anyMarker.ReplaceAllString(out, "")
	i := 0
	for j := 0; j < len(base) && i < len(out); j++ {
		if base[j] == out[i] {
			i++
		}
	}
	return i == len(out)
}

func TestLogRulesOnlyRemoveMore(t *testing.T) {
	frags := []string{
		"Authorization: ", `"authorization":`, "authorization=[", "basic ", "Digest ", "ApiKey ",
		"token=", `"token":`, "secret: ", "tokens=", "{", "} ", "] ",
		`"q7` + `wz x" `, "q7" + "wz ", "Zx9" + "kQ27vTmB41pLw8=", "sk-" + "a1b2c3d4e5f6a7b8", "=", ", ", "\n",
	}
	starts := []string{"", "Authorization: ", "credentials: "}
	failed := 0
	for _, a := range starts {
		for _, b := range frags {
			for _, c := range frags {
				for _, d := range frags {
					in := a + b + c + d
					base, out := redactWithoutLogRules(t, in), Redact(in)
					if !onlyRemoves(base, out) {
						t.Errorf("Redact(%q) = %q keeps text that is gone without the log rules: %q", in, out, base)
						failed++
					}
					if again := Redact(out); again != out {
						t.Errorf("Redact(%q) = %q, then %q", in, out, again)
						failed++
					}
					if failed > 20 {
						t.Fatal("too many failures")
					}
				}
			}
		}
	}
}

func TestRedactHeaderParameters(t *testing.T) {
	const auth = "[REDACTED:auth-header]"
	short := "wren" + "7fox"
	opaque := "Zx9" + "kQ27vT" + "mB41pLw8"
	key := "k3" + "yname" + "abcdefghij"
	cases := []struct{ name, in, want, secret string }{
		{"quoted_parameter", `Authorization: token="` + short + `" status=401`, "Authorization: " + auth + " status=401", short},
		{"single_quoted_parameter", "Authorization: token='" + short + "'", "Authorization: " + auth, short},
		{"unknown_parameter", `Authorization: value="` + short + `"`, "Authorization: " + auth, short},
		{"unclosed_parameter", `Authorization: value="` + short, "Authorization: " + auth, short},
		{"object", "authorization: {token: " + short + "} done", "authorization: {" + auth + "} done", short},
		{"object_unknown_key", "authorization: {value: " + short + "} done", "authorization: {" + auth + "} done", short},
		{"object_later_key", "authorization={kind: app, value: " + short + "} done", "authorization={" + auth + "} done", short},
		{"object_json", `{"authorization":{"kind":"a}b","value":"` + short + `"},"n":1}`, `{"authorization":{` + auth + `},"n":1}`, short},
		{"object_escaped_json", `{\"authorization\":{\"value\":\"` + short + `\"},\"n\":1}`, `{\"authorization\":{` + auth + `},\"n\":1}`, short},
		{"object_unclosed", "authorization: {value: " + short + "\nnext", "authorization: {" + auth + "\nnext", short},
		{"nested_key", "authorization: value: " + short, "authorization: " + auth, short},
		{"nested_key_quoted", `authorization: value: "` + short + `"`, "authorization: " + auth, short},
		{"known_scheme_parameter", `Authorization: Token token="` + short + `" status=401`, "Authorization: Token " + auth + " status=401", short},
		{"known_scheme_later_parameter", `Authorization: Digest username="bob", response="` + short + `"`, "Authorization: Digest " + auth, short},
		{"unknown_scheme_parameter", `Authorization: Signature signature="` + short + `"`, "Authorization: " + auth, short},
		{"unknown_scheme_later_parameter", `Authorization: Hawk id=bob, mac=` + short + " status=401", "Authorization: " + auth + " status=401", short},
		{"padding_before_quote", `{"Authorization":"` + opaque + `=","n":1}`, `{"Authorization":"` + auth + `","n":1}`, opaque},
		{"next_attribute_stays", "Authorization: " + opaque + ` msg="kept"`, "Authorization: " + auth + ` msg="kept"`, opaque},

		{"scheme_after_key", "credentials: Basic " + opaque, "credentials: " + redacted + " " + auth, opaque},
		{"scheme_before_key", "basic " + key + `_token="` + short + `"`, "", short},
		{"sk_name_before_key", "sk-" + key + `-token="` + short + `"`, "", short},
	}
	dir := t.TempDir()
	l, err := Open(opts(dir, newClock(time.Now())))
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			out := Redact(tc.in)
			if strings.Contains(out, tc.secret) {
				t.Errorf("Redact(%q) = %q still holds %q", tc.in, out, tc.secret)
			}
			if tc.want != "" && out != tc.want {
				t.Errorf("Redact(%q) = %q, want %q", tc.in, out, tc.want)
			}
			if again := Redact(out); again != out {
				t.Errorf("Redact is not idempotent on %q: got %q", out, again)
			}
		})
		l.Slog().Error(tc.in, "value", tc.in)
	}
	closeLog(t, l)
	persisted := read(t, filepath.Join(dir, "devcouncil.log"))
	for _, tc := range cases {
		if strings.Contains(persisted, tc.secret) {
			t.Errorf("devcouncil.log holds the value of %s", tc.name)
		}
	}
}
