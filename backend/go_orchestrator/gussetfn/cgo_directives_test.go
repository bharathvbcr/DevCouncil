package gussetfn

import (
	"bufio"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

// cgoLinkDir matches a #cgo LDFLAGS directive that names a library directory.
var cgoLinkDir = regexp.MustCompile(`^\s*#cgo\b[^:]*\bLDFLAGS:.*(^|\s)-L`)

// TestNoCgoDirectiveNamesALibraryDirectory holds the module to linking the
// gusset engine through CGO_LDFLAGS only (see engine.go). Go 1.26.11 and
// 1.27.4 (GO-2026-6853) refuse a build when a local -L directory named by a
// #cgo line holds a library with LLVM bitcode, and every Rust staticlib
// carries some, so a directive pointing at cargo output breaks any go command
// run from above that directory.
func TestNoCgoDirectiveNamesALibraryDirectory(t *testing.T) {
	root, err := filepath.Abs("..")
	if err != nil {
		t.Fatal(err)
	}
	var scanned int
	err = filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() {
			if name := d.Name(); path != root && (name == "testdata" || name == "vendor" || strings.HasPrefix(name, ".")) {
				return filepath.SkipDir
			}
			return nil
		}
		if !strings.HasSuffix(path, ".go") {
			return nil
		}
		f, err := os.Open(path)
		if err != nil {
			return err
		}
		defer f.Close()
		scanned++
		sc := bufio.NewScanner(f)
		sc.Buffer(make([]byte, 0, 64<<10), 1<<20)
		for line := 1; sc.Scan(); line++ {
			if cgoLinkDir.MatchString(sc.Text()) {
				rel, _ := filepath.Rel(root, path)
				t.Errorf("%s:%d: #cgo LDFLAGS names a -L directory; link through CGO_LDFLAGS (rust/gusset-engine/cgo-env.sh) instead: %s", rel, line, strings.TrimSpace(sc.Text()))
			}
		}
		return sc.Err()
	})
	if err != nil {
		t.Fatal(err)
	}
	// engine.go alone proves the walk reached this package's own sources.
	if scanned == 0 {
		t.Fatal("scanned no Go files; the walk did not run")
	}
}
