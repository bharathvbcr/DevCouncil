package prgate

import (
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

// Every manvi command links this package, so a pattern compiled at package
// level is paid for by commands that never look at a pull request.
func TestPatternsAreNotCompiledAtInit(t *testing.T) {
	atInit := regexp.MustCompile(`^(?:var |\t)\w+\s*=\s*regexp\.(?:MustCompile|MustCompilePOSIX)\(`)
	files, err := filepath.Glob("*.go")
	if err != nil {
		t.Fatal(err)
	}
	lazy := 0
	for _, file := range files {
		if strings.HasSuffix(file, "_test.go") {
			continue
		}
		raw, err := os.ReadFile(file) // #nosec G304 -- this package's own source
		if err != nil {
			t.Fatal(err)
		}
		for i, line := range strings.Split(string(raw), "\n") {
			if atInit.MatchString(line) {
				t.Errorf("%s:%d compiles a pattern at init; use lazyRegexp", file, i+1)
			}
			if strings.Contains(line, "= lazyRegexp(") {
				lazy++
			}
		}
	}
	if lazy == 0 {
		t.Error("found no lazyRegexp pattern; the check above is reading the wrong files")
	}
}
