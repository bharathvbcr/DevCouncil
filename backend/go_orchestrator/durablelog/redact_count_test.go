package durablelog

import "testing"

// Agent hosts (Manvi, Jarvis) log model usage; a token count is what a reader
// debugging cost or truncation needs, and it is never a credential.
func TestRedactKeepsTokenCountsAndStillRedactsTokens(t *testing.T) {
	cases := []struct{ in, want string }{
		{"usage input_tokens=1234 output_tokens=56", "usage input_tokens=1234 output_tokens=56"},
		{`{"max_tokens": 4096, "total_tokens":"77"}`, `{"max_tokens": 4096, "total_tokens":"77"}`},
		{"tokens: 12", "tokens: 12"},
		// Singular token keys stay redacted, numeric or not: a one-time code.
		{"token=123456", "token=" + redacted},
		{"access_token=abcDEF123", "access_token=" + redacted},
		// A plural key with a non-numeric value is not a count.
		{"tokens=ghs_notacount", "tokens=" + redacted},
		{"api_key: 4096", "api_key: " + redacted},
		{"password=1234", "password=" + redacted},
	}
	for _, c := range cases {
		if got := Redact(c.in); got != c.want {
			t.Errorf("Redact(%q) = %q, want %q", c.in, got, c.want)
		}
		if again := Redact(Redact(c.in)); again != Redact(c.in) {
			t.Errorf("Redact is not idempotent on %q: %q", c.in, again)
		}
	}
}
