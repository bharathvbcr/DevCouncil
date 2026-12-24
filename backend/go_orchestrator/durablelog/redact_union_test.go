package durablelog

import (
	"context"
	"errors"
	"log/slog"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
	"time"
)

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

var (
	word      = regexp.MustCompile(`[A-Za-z0-9]{4,}`)
	wordChars = regexp.MustCompile(`[^A-Za-z0-9]+`)
)

// keepsMore says what out, the redacted form of in, still holds although one of
// the two older versions removed it, or "". A word that in holds once must not
// come back, and no text may: 7a1f0f742 is compared by letters and digits only,
// because it could take the brace of an object for its value.
func keepsMore(in, out string) string {
	base440, base7a1 := redact440(in), oldRedact(in)
	for name, base := range map[string]string{"440881e74": base440, "7a1f0f742": base7a1} {
		plain, kept := anyMarker.ReplaceAllString(base, " "), anyMarker.ReplaceAllString(out, " ")
		for _, w := range word.FindAllString(in, -1) {
			if strings.Count(in, w) == 1 && !strings.Contains(plain, w) && strings.Contains(kept, w) {
				return name + " removed " + w + ": " + base
			}
		}
	}
	if !onlyRemoves(base440, out) {
		return "440881e74 kept less: " + base440
	}
	letters := func(s string) string { return wordChars.ReplaceAllString(anyMarker.ReplaceAllString(s, ""), "") }
	if !onlyRemoves(letters(base7a1), letters(out)) {
		return "7a1f0f742 kept less: " + base7a1
	}
	return ""
}

// eachText calls f with every start followed by three fragments. "#" in a
// fragment becomes a letter for its place, so that its words are unique.
func eachText(starts, frags []string, f func(string)) {
	at := func(frag, place string) string { return strings.ReplaceAll(frag, "#", place) }
	for _, a := range starts {
		for _, b := range frags {
			for _, c := range frags {
				for _, d := range frags {
					f(a + at(b, "x") + at(c, "y") + at(d, "z"))
				}
			}
		}
	}
}

func TestRedactRemovesWhatOlderVersionsRemoved(t *testing.T) {
	t.Parallel()
	failed := 0
	eachText([]string{"Authorization: ", "credentials: "}, []string{
		"Authorization: ", `"authorization":`, "authorization=[", "basic ", "Hawk ",
		"token=", `"token":`, "secret: ", "{", "} ", "] ",
		`"q7` + `wz# x" `, "q7" + "wz# ", "Zx9" + "kQ27vTmB41pLw8#=", "sk-" + "a1b2c3d4e5f6a7b8#", "=", ", ", "\n",
	}, func(in string) {
		out := Redact(in)
		if more := keepsMore(in, out); more != "" {
			t.Errorf("Redact(%q) = %q; %s", in, out, more)
			failed++
		}
		if again := Redact(out); again != out {
			t.Errorf("Redact(%q) = %q, then %q", in, out, again)
			failed++
		}
		if failed > 20 {
			t.Fatal("too many failures")
		}
	})
}

// logBodies writes one record per attribute list and returns the records as the
// file holds them, without time, level and target.
func logBodies(t *testing.T, msg string, records [][]slog.Attr) []string {
	t.Helper()
	dir := t.TempDir()
	o := opts(dir, newClock(time.Now()))
	o.QueueSize, o.MaxFileBytes = len(records)+1, 1<<30
	l, err := Open(o)
	if err != nil {
		t.Fatal(err)
	}
	for _, attrs := range records {
		l.Slog().LogAttrs(context.Background(), slog.LevelError, msg, attrs...)
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	l.Close(ctx)
	var bodies []string
	for line := range strings.Lines(read(t, filepath.Join(dir, "devcouncil.log"))) {
		if _, body, ok := strings.Cut(strings.TrimSuffix(line, "\n"), " ERROR [mcp] "); ok {
			bodies = append(bodies, body)
		}
	}
	if len(bodies) != len(records) || l.Dropped() != 0 {
		t.Fatalf("%d records in the file, want %d (dropped %d)", len(bodies), len(records), l.Dropped())
	}
	return bodies
}

// Whole records: the older versions redacted a record after its values were
// quoted, so a line break inside a value did not end a match.
func TestRecordsRemoveWhatOlderVersionsRemoved(t *testing.T) {
	t.Parallel()
	var records [][]slog.Attr
	eachText([]string{"", "secret: ", "Authorization: ", `{"token":`}, []string{
		"\n", "\r\n", `"`, "'", "\\", "token=", "authorization: {", "Bearer ", ", ", "} ",
		"q7" + "wz# ", "Zx9" + "kQ27vTmB41pLw8#=",
	}, func(v string) {
		records = append(records, []slog.Attr{slog.String("err", v), slog.String("next", "tail7 end")})
	})
	for _, v := range []string{"q7" + "wzab\nc3" + "defg", `q7` + `wzab" c3` + `defg`} {
		records = append(records, []slog.Attr{slog.String("token", v), slog.String("next", "tail7 end")})
	}
	failed := 0
	for i, body := range logBodies(t, "bad reply", records) {
		if more := keepsMore(oldRecord("bad reply", records[i]...), body); more != "" {
			t.Errorf("attributes %q were logged as %q; %s", records[i], body, more)
			if failed++; failed > 20 {
				t.Fatal("too many failures")
			}
		}
	}
}

type textValue string

func (v textValue) String() string { return string(v) }

func TestRecordsRedactMultilineValues(t *testing.T) {
	line1, line2 := "Zx9"+"kQ27vTmB41pLw8", "Rt5"+"mN83wYcD62sKf1"
	for name, attr := range map[string]slog.Attr{
		"newline":       slog.String("err", "secret: "+line1+"\n"+line2),
		"crlf":          slog.String("err", "token="+line1+"\r\n"+line2),
		"error":         slog.Any("err", errors.New("bad reply: secret: "+line1+"\n"+line2)),
		"stringer":      slog.Any("err", textValue("secret: "+line1+"\n"+line2)),
		"group":         slog.Group("g", slog.String("err", "secret: "+line1+"\n"+line2)),
		"key_after_key": slog.String("err", `"token":secret: `+line2),
		"quoted":        slog.String("err", "x\ntoken=\""+line1+"\" then secret: "+line1+"\n"+line2),
		"header":        slog.String("err", "Authorization: Hawk id=\"bob\", mac=\""+line1+"\"\nsecret: "+line2),
		"object":        slog.String("err", "authorization: {\n  \"value\": \""+line1+"\"\n}\nsecret: "+line2),
	} {
		t.Run(name, func(t *testing.T) {
			body := logBodies(t, "bad reply", [][]slog.Attr{{attr, slog.String("next", "kept")}})[0]
			if strings.Contains(body, line1) || strings.Contains(body, line2) {
				t.Errorf("logged as %q", body)
			}
			if !strings.HasSuffix(body, " next=kept") {
				t.Errorf("the next attribute is gone: %q", body)
			}
		})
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
		{"key_in_parameter", `Authorization: Token a="token":` + short, "", short},
		{"key_in_later_parameter", `Authorization: Digest a=1, b="secret":` + short, "", short},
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
			t.Fatalf("devcouncil.log holds the value of %s:\n%s", tc.name, persisted)
		}
	}
}
