package policy

import (
	"os"
	"path/filepath"
	"testing"
)

// A pattern is judged by what it can reach, also where the system allows no
// file such a name and says so when it is asked for one.
func TestAPatternIsJudgedByWhatItCanReach(t *testing.T) {
	root := hostRepo(t)
	writeFiles(t, root, "src/a.rs", "src/b.ts", "src/deep/c.ts", "dist/a.js", "x.o")
	for _, line := range []string{
		"rm *.o", "rm -f dist/*", "rm -rf dist/*", "cp src/*.ts dist/", "mv *.o dist/", "chmod +x src/?.rs", "sed -i s/a/b/ src/*.rs",
		"git checkout -- 'src/*.rs'", "git diff -- '*.rs'", "git log --oneline -- 'src/*'", "git add src/*", "ls src/*", "cat src/?.rs",
		"npx prettier --write 'src/**/*.ts'", "rustfmt src/*.rs", "tar czf x.tgz src/*", "echo hi > 'src/a?.txt'",
	} {
		if d := judgeLine(root, line); d.Severity == Hard {
			t.Errorf("%s: %s %s", line, d.Rule, d.Reason)
		}
	}
	files := FileGate{Root: root, HardRules: true}
	for _, path := range []string{"../*.o", "src/../../?.rs", filepath.Join(filepath.Dir(root), "*.rs")} {
		if d := files.EvaluateFileChange(path, hostTask(), "", false); d.Rule != RuleOutsideRoot {
			t.Errorf("%s: %+v", path, d)
		}
	}
	writeFiles(t, root, ".env", "secrets/key.txt")
	for _, line := range []string{
		"rm *", "rm .e*", "rm -f .en?", "cat .e*", "cat secrets/*", "rm -rf secret?", "git rm -f -- '.e*'", "rm -rf .gi?", "cp .e* dist/",
	} {
		if d := judgeLine(root, line); d.Severity != Hard || d.Rule == RuleOutsideRoot {
			t.Errorf("%s: %+v", line, d)
		}
	}
}

// Only a pattern counts as missing for its name.
func TestAPatternNoFileCanHaveIsNotEveryInvalidName(t *testing.T) {
	for _, tt := range []struct {
		path string
		err  error
	}{
		{"src/a.rs", errInvalidName}, {"src/a|b.rs", errInvalidName}, {`\\?\C:\src\a.rs`, errInvalidName},
		{"src/*.rs", os.ErrPermission}, {"src/?.rs", os.ErrInvalid},
	} {
		if filepath.Separator != '\\' && tt.path[0] == '\\' {
			continue // a volume only there
		}
		if isMissingPathErr(&os.PathError{Op: "lstat", Path: tt.path, Err: tt.err}) {
			t.Errorf("%s with %v counts as missing", tt.path, tt.err)
		}
	}
}
