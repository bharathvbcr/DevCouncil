package version

import "testing"

func TestFormatBuildID(t *testing.T) {
	cases := []struct {
		name     string
		rev      string
		modified string
		want     string
	}{
		{"empty revision", "", "", "unknown"},
		{"clean short revision", "abc1234", "false", "abc1234"},
		{"clean full sha truncated to 12", "0123456789abcdef0123456789abcdef", "false", "0123456789ab"},
		{"dirty full sha", "0123456789abcdef0123456789abcdef", "true", "0123456789ab-dirty"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := formatBuildID(tc.rev, tc.modified); got != tc.want {
				t.Fatalf("formatBuildID(%q, %q) = %q, want %q", tc.rev, tc.modified, got, tc.want)
			}
		})
	}
}

func TestBuildIDIsNonEmpty(t *testing.T) {
	if got := BuildID(); got == "" {
		t.Fatal("BuildID() returned empty string")
	}
}
