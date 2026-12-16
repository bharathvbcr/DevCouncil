package devmap

import (
	"math/rand/v2"
	"regexp"
	"strings"
	"testing"
)

func TestIsFullSHA40Parity(t *testing.T) {
	fullSHARe := regexp.MustCompile(`^[0-9a-f]{40}$`)

	check := func(s string) {
		t.Helper()
		if got, want := isFullSHA40(s), fullSHARe.MatchString(s); got != want {
			t.Errorf("isFullSHA40(%q) = %v, want %v", s, got, want)
		}
	}

	// Length boundaries and adversarial inputs.
	cases := []string{
		"",
		"0",
		strings.Repeat("a", 39),
		strings.Repeat("a", 40),
		strings.Repeat("a", 41),
		strings.Repeat("f", 64),
		strings.Repeat("0", 40),
		"0123456789abcdef0123456789abcdef01234567",
		"0123456789ABCDEF0123456789abcdef01234567",
		strings.Repeat("A", 40),
		strings.Repeat("g", 40),
		strings.Repeat("a", 39) + "\n",
		"\n" + strings.Repeat("a", 39),
		strings.Repeat("a", 40) + "\n",
		" " + strings.Repeat("a", 39),
		strings.Repeat("a", 39) + " ",
		strings.Repeat("a", 39) + "\x00",
		strings.Repeat("a", 38) + "é", // 40 bytes in UTF-8, 39 runes
	}
	for _, s := range cases {
		check(s)
	}

	// Exhaustive single-byte equivalence across all 256 byte values at start, middle, and end.
	base39 := strings.Repeat("a", 39)
	prefix20 := strings.Repeat("0", 20)
	suffix19 := strings.Repeat("f", 19)
	for b := 0; b < 256; b++ {
		ch := string([]byte{byte(b)})
		check(ch + base39)
		check(prefix20 + ch + suffix19)
		check(base39 + ch)
	}

	// Deterministic pseudo-random parity sweep.
	rng := rand.New(rand.NewPCG(40, 2026))
	const alphabet = "0123456789abcdefABCDEFgG/-_ \n\t\x00"
	for range 500 {
		n := 38 + rng.IntN(5) // 38..42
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
