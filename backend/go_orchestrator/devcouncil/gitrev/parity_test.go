package gitrev

import (
	"math/rand/v2"
	"regexp"
	"strings"
	"testing"
)

func TestGitrevASCIIParity(t *testing.T) {
	zeroSHARe := regexp.MustCompile(`^0+$`)
	refTokenRe := regexp.MustCompile(`^[A-Za-z0-9._/@~^-]+$`)
	shaSyntaxRe := regexp.MustCompile(`^[0-9a-fA-F]{7,64}$`)
	fullSHARe := regexp.MustCompile(`^[0-9a-f]{40,64}$`)
	sha40Re := regexp.MustCompile(`^[0-9a-f]{40}$`)

	wantRefToken := func(rev string) bool {
		return rev != "" && !strings.HasPrefix(rev, "-") && refTokenRe.MatchString(rev)
	}

	t.Run("IsRefToken", func(t *testing.T) {
		check := func(s string) {
			t.Helper()
			if got, want := IsRefToken(s), wantRefToken(s); got != want {
				t.Errorf("IsRefToken(%q) = %v, want %v", s, got, want)
			}
		}

		// Security, option-injection, shell-metacharacter, and valid ref corpus.
		cases := []string{
			"", "-", "--", "-n", "-HEAD", "--upload-pack=evil", "--exec=id",
			"HEAD", "HEAD~1", "HEAD^2", "origin/main", "refs/heads/feat-1.2_3",
			"v1.0.0", "main@{0}", "a-b", ".", "/", "@", "~", "^", "_",
			"main;rm -rf /", "main|cat /etc/passwd", "main&id", "$(id)", "`id`",
			"a b", "a\tb", "a\nb", "a\rb", "a\x00b", "main\n", "\nmain",
			"café", "main\u200b", "refs/heads/a:b", "main..HEAD", "main...HEAD",
			"HEAD^{commit}", "a\\b", "a'b", `a"b`, "a*b", "a?b", "a[0]",
		}
		for _, s := range cases {
			check(s)
		}

		// Exhaustive 256-byte sweep at single, leading, middle, and trailing positions.
		for b := 0; b < 256; b++ {
			ch := string([]byte{byte(b)})
			check(ch)
			check(ch + "main")
			check("a" + ch + "b")
			check("main" + ch)
		}

		rng := rand.New(rand.NewPCG(1, 2026))
		const alphabet = "AZaz09._/@~^- ;|&$\n\r\t\x00:*?\\'\""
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
	})

	t.Run("IsFullSHA", func(t *testing.T) {
		check := func(s string) {
			t.Helper()
			if got, want := IsFullSHA(s), fullSHARe.MatchString(s); got != want {
				t.Errorf("IsFullSHA(%q) = %v, want %v", s, got, want)
			}
		}

		for _, n := range []int{0, 1, 7, 39, 40, 41, 63, 64, 65} {
			check(strings.Repeat("a", n))
			check(strings.Repeat("0", n))
			check(strings.Repeat("A", n))
		}
		cases := []string{
			"0123456789abcdef0123456789abcdef01234567",
			"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
			strings.Repeat("a", 39) + "\n",
			strings.Repeat("a", 40) + "\n",
			strings.Repeat("a", 38) + "é",
		}
		for _, s := range cases {
			check(s)
		}

		for _, total := range []int{40, 64} {
			tail := strings.Repeat("a", total-1)
			midL := strings.Repeat("0", total/2)
			midR := strings.Repeat("f", total-total/2-1)
			for b := 0; b < 256; b++ {
				ch := string([]byte{byte(b)})
				check(ch + tail)
				check(midL + ch + midR)
				check(tail + ch)
			}
		}

		rng := rand.New(rand.NewPCG(2, 2026))
		const alphabet = "0123456789abcdefABCDEFgG \n\x00"
		for range 500 {
			n := 38 + rng.IntN(29) // 38..66
			buf := make([]byte, n)
			for i := range buf {
				if rng.IntN(10) == 0 {
					buf[i] = byte(rng.IntN(256))
				} else {
					buf[i] = alphabet[rng.IntN(len(alphabet))]
				}
			}
			check(string(buf))
		}
	})

	t.Run("IsSHA40", func(t *testing.T) {
		check := func(s string) {
			t.Helper()
			if got, want := IsSHA40(s), sha40Re.MatchString(s); got != want {
				t.Errorf("IsSHA40(%q) = %v, want %v", s, got, want)
			}
		}

		for _, n := range []int{0, 1, 7, 39, 40, 41, 64} {
			check(strings.Repeat("a", n))
			check(strings.Repeat("A", n))
		}
		base39 := strings.Repeat("a", 39)
		midL := strings.Repeat("0", 20)
		midR := strings.Repeat("f", 19)
		for b := 0; b < 256; b++ {
			ch := string([]byte{byte(b)})
			check(ch + base39)
			check(midL + ch + midR)
			check(base39 + ch)
		}

		rng := rand.New(rand.NewPCG(3, 2026))
		const alphabet = "0123456789abcdefABCDEFgG \n\x00"
		for range 500 {
			n := 38 + rng.IntN(5) // 38..42
			buf := make([]byte, n)
			for i := range buf {
				if rng.IntN(10) == 0 {
					buf[i] = byte(rng.IntN(256))
				} else {
					buf[i] = alphabet[rng.IntN(len(alphabet))]
				}
			}
			check(string(buf))
		}
	})

	t.Run("IsSHASyntax", func(t *testing.T) {
		check := func(s string) {
			t.Helper()
			if got, want := IsSHASyntax(s), shaSyntaxRe.MatchString(s); got != want {
				t.Errorf("IsSHASyntax(%q) = %v, want %v", s, got, want)
			}
		}

		for _, n := range []int{0, 1, 6, 7, 8, 40, 63, 64, 65} {
			check(strings.Repeat("a", n))
			check(strings.Repeat("F", n))
			check(strings.Repeat("0", n))
		}
		for _, total := range []int{7, 64} {
			tail := strings.Repeat("a", total-1)
			midL := strings.Repeat("0", total/2)
			midR := strings.Repeat("F", total-total/2-1)
			for b := 0; b < 256; b++ {
				ch := string([]byte{byte(b)})
				check(ch + tail)
				check(midL + ch + midR)
				check(tail + ch)
			}
		}

		rng := rand.New(rand.NewPCG(4, 2026))
		const alphabet = "0123456789abcdefABCDEFgG/:@` \n\x00"
		for range 500 {
			n := 5 + rng.IntN(62) // 5..66
			buf := make([]byte, n)
			for i := range buf {
				if rng.IntN(10) == 0 {
					buf[i] = byte(rng.IntN(256))
				} else {
					buf[i] = alphabet[rng.IntN(len(alphabet))]
				}
			}
			check(string(buf))
		}
	})

	t.Run("IsZeroSHA", func(t *testing.T) {
		check := func(s string) {
			t.Helper()
			if got, want := IsZeroSHA(s), zeroSHARe.MatchString(s); got != want {
				t.Errorf("IsZeroSHA(%q) = %v, want %v", s, got, want)
			}
		}

		for _, n := range []int{0, 1, 2, 7, 40, 64, 65} {
			check(strings.Repeat("0", n))
		}
		zeros39 := strings.Repeat("0", 39)
		zeros20 := strings.Repeat("0", 20)
		zeros19 := strings.Repeat("0", 19)
		for b := 0; b < 256; b++ {
			ch := string([]byte{byte(b)})
			check(ch)
			check(ch + zeros39)
			check(zeros20 + ch + zeros19)
			check(zeros39 + ch)
		}

		rng := rand.New(rand.NewPCG(5, 2026))
		const alphabet = "01oO \n\x00"
		for range 200 {
			n := rng.IntN(48)
			buf := make([]byte, n)
			for i := range buf {
				if rng.IntN(10) == 0 {
					buf[i] = byte(rng.IntN(256))
				} else {
					buf[i] = alphabet[rng.IntN(len(alphabet))]
				}
			}
			check(string(buf))
		}
	})
}
