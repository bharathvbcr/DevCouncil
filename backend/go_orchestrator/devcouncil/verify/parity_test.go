package verify

import (
	"math/rand/v2"
	"regexp"
	"testing"
)

func TestIsValidEnvNameParity(t *testing.T) {
	envNameRE := regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)

	check := func(s string) {
		t.Helper()
		if got, want := isValidEnvName(s), envNameRE.MatchString(s); got != want {
			t.Errorf("isValidEnvName(%q) = %v, want %v", s, got, want)
		}
	}

	// Security / env-injection and boundary corpus.
	cases := []string{
		"", "_", "_0", "0", "0FOO", "A", "a", "PATH", "GO_FLAGS", "a_1_Z",
		"LD_PRELOAD=evil", "FOO=bar", "FOO\nBAR", "FOO\rBAR", "FOO\x00BAR",
		"FOO BAR", "FOO\tBAR", "FOO-BAR", "FOO.BAR", "$FOO", "-FOO",
		"FOO\n", "\nFOO", "café", "FOO\u200b", "a:b", "a/b",
	}
	for _, s := range cases {
		check(s)
	}

	// Exhaustive 256-byte sweep at single, leading, middle, and trailing positions.
	for b := 0; b < 256; b++ {
		ch := string([]byte{byte(b)})
		check(ch)
		check(ch + "FOO")
		check("A" + ch + "B")
		check("FOO" + ch)
	}

	rng := rand.New(rand.NewPCG(6, 2026))
	const alphabet = "AZaz09_-=. $\n\r\t\x00/:@"
	for range 500 {
		n := rng.IntN(24)
		buf := make([]byte, n)
		for i := range buf {
			if rng.IntN(8) == 0 {
				buf[i] = byte(rng.IntN(256))
			} else {
				buf[i] = alphabet[rng.IntN(len(alphabet))]
			}
		}
		check(string(buf))
	}
}

func TestStripNonAlnumParity(t *testing.T) {
	nonAlnumRE := regexp.MustCompile(`[^A-Za-z0-9]`)

	check := func(s string) {
		t.Helper()
		if got, want := stripNonAlnum(s), nonAlnumRE.ReplaceAllString(s, ""); got != want {
			t.Errorf("stripNonAlnum(%q) = %q, want %q", s, got, want)
		}
	}

	cases := []string{
		"",
		"abcXYZ0123456789",
		"missing_test",
		"drift/schema:v2",
		"a-b_c.d",
		"hello world!\n\t\r\x00",
		"é",
		"日本語",
		"🚀",
		"aé1_b-2/c:3🚀Z",
		"\xff\xfeabc\x80def\xc3", // invalid UTF-8 bytes mixed with ASCII alnum
		"---___///",
	}
	for _, s := range cases {
		check(s)
	}

	// Exhaustive 256-byte sweep individually and concatenated.
	allBytes := make([]byte, 256)
	for b := 0; b < 256; b++ {
		allBytes[b] = byte(b)
		check(string([]byte{byte(b)}))
	}
	check(string(allBytes))

	rng := rand.New(rand.NewPCG(7, 2026))
	for range 500 {
		n := rng.IntN(48)
		buf := make([]byte, n)
		for i := range buf {
			buf[i] = byte(rng.IntN(256))
		}
		check(string(buf))
	}
}
