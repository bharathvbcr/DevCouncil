package proc

import (
	"slices"
	"strings"
	"testing"
)

func TestScrubEnvKeepsOnlyTheAllowlistAndTheNamedExtras(t *testing.T) {
	environ := []string{
		"PATH=/usr/bin", "HOME=/home/u", "LC_ALL=C",
		"GITHUB_TOKEN=ghp_x", "AWS_SECRET_ACCESS_KEY=x", "NODE_OPTIONS=--require=/evil.js",
		"WANTED=1", "NOEQUALS", "path=/lowercase/is/another/name",
	}
	got := scrubEnv("linux", environ, []string{"WANTED"})
	want := []string{"PATH=/usr/bin", "HOME=/home/u", "LC_ALL=C", "WANTED=1"}
	if !slices.Equal(got, want) {
		t.Fatalf("ScrubEnv = %q, want %q", got, want)
	}
}

// A nil Cmd.Env inherits everything, so an empty result must still be a
// non-nil slice.
func TestScrubEnvNeverReturnsNil(t *testing.T) {
	for _, environ := range [][]string{nil, {}, {"GITHUB_TOKEN=x"}} {
		if got := ScrubEnv(environ); got == nil || len(got) != 0 {
			t.Fatalf("ScrubEnv(%q) = %#v", environ, got)
		}
	}
}

// A child on Windows needs its folders under their Windows names, and Windows
// names variables without regard to case. Elsewhere neither holds.
func TestScrubEnvReadsNamesAsThePlatformDoes(t *testing.T) {
	environ := []string{
		"Path=p", "LocalAppData=l", "UserProfile=u", "Extra_One=e", "GITHUB_TOKEN=s", "AppData=a",
	}
	extra := []string{"EXTRA_ONE"}
	got := strings.Join(scrubEnv("windows", environ, extra), " ")
	if want := "Path=p LocalAppData=l UserProfile=u Extra_One=e"; got != want {
		t.Errorf("windows: got %q, want %q", got, want)
	}
	if got := scrubEnv("windows", []string{"PATH=first", "TMP=t", "Path=last"}, nil); !slices.Equal(got, []string{"Path=last", "TMP=t"}) {
		t.Errorf("windows: two spellings of one name gave %q", got)
	}
	if got := scrubEnv("linux", append(environ, "LOCALAPPDATA=l", "USERPROFILE=u"), extra); len(got) != 0 {
		t.Errorf("linux matches names exactly and has no Windows folders, got %q", got)
	}
}
