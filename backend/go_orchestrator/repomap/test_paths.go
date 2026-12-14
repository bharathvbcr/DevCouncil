package repomap

import "strings"

// isTestPath reports whether a path names a test file under the canonical rule
// pinned by protocols/test-paths/v1.json (shared with Rust's dc-glob and Go's
// devcouncil/verify). Kept local to repomap so this package stays a stdlib-only
// leaf with no import cycles.
func isTestPath(p string) bool {
	norm := strings.ReplaceAll(p, "\\", "/")
	dir, name := "", norm
	if i := strings.LastIndexByte(norm, '/'); i >= 0 {
		dir, name = norm[:i], norm[i+1:]
		for _, segment := range strings.Split(dir, "/") {
			switch strings.ToLower(segment) {
			case "test", "tests", "spec", "specs", "__tests__", "testing", "e2e", "testdata":
				return true
			}
		}
	}
	return isTestFileName(name)
}

func isTestFileName(name string) bool {
	lowered := strings.ToLower(name)
	stem, _, _ := strings.Cut(name, ".")
	loweredStem, _, _ := strings.Cut(lowered, ".")
	for _, prefix := range []string{"test_", "spec_"} {
		if strings.HasPrefix(lowered, prefix) {
			return true
		}
	}
	for _, infix := range []string{".test.", ".tests.", ".spec.", "_test.", "_tests.", "_spec.", "-test.", "-tests.", "-spec."} {
		if strings.Contains(lowered, infix) {
			return true
		}
	}
	switch loweredStem {
	case "test", "tests", "spec", "specs":
		return true
	}
	for _, suffix := range []string{"Test", "Tests", "Spec", "Specs"} {
		if strings.HasSuffix(stem, suffix) {
			return true
		}
	}
	return false
}
