package lappi

import (
	"regexp"
	"strings"
	"testing"
)

func TestKindAndBackendASCIIParity(t *testing.T) {
	kindRE := regexp.MustCompile(`^[a-z][a-z0-9_]{0,63}$`)
	backendRE := regexp.MustCompile(`^[!-~]{1,256}$`)

	kindCases := []string{
		"", "a", "a_0", "A", "0a", "a-b", "a b",
		"a" + strings.Repeat("b", 63),
		"a" + strings.Repeat("b", 64),
		"refusal_over_cap", "é",
	}
	for _, s := range kindCases {
		if got, want := isValidKind(s), kindRE.MatchString(s); got != want {
			t.Errorf("isValidKind(%q) = %v, want %v", s, got, want)
		}
	}

	backendCases := []string{
		"", "!", "~", "qd-metal/qwen3.5-2b-base/tessl",
		"ensemble/3[a,b,c]", "has space", "has\ttab", "\x1f", "\x7f", "é",
		strings.Repeat("x", 256),
		strings.Repeat("x", 257),
	}
	for _, s := range backendCases {
		if got, want := isValidBackend(s), backendRE.MatchString(s); got != want {
			t.Errorf("isValidBackend(%q) = %v, want %v", s, got, want)
		}
	}

	// Exhaustive 256-byte sweep across first, middle, and trailing positions.
	for b := 0; b < 256; b++ {
		ch := string([]byte{byte(b)})
		for _, s := range []string{ch, ch + "a", "a" + ch + "b", "a" + ch} {
			if got, want := isValidKind(s), kindRE.MatchString(s); got != want {
				t.Errorf("isValidKind(%q) = %v, want %v", s, got, want)
			}
			if got, want := isValidBackend(s), backendRE.MatchString(s); got != want {
				t.Errorf("isValidBackend(%q) = %v, want %v", s, got, want)
			}
		}
	}
}
