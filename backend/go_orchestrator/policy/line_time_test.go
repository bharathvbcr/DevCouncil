package policy

import (
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

// ticking is a clock that goes on by step whenever it is read, so an allowance
// ends after a number of steps and not after a time.
func ticking(step time.Duration) func() time.Time {
	at := time.Unix(0, 0)
	return func() time.Time {
		at = at.Add(step)
		return at
	}
}

// shippedLineAllowance is what lineAllowance is outside of tests. TestMain gives
// a line far more, so that a slow machine decides no test that is about
// something else; a test about the time brings a LineTime of its own.
var shippedLineAllowance = lineAllowance

func TestTheAllowanceOfALine(t *testing.T) {
	if shippedLineAllowance != LineAllowance || LineAllowance != 2*time.Second {
		t.Errorf("a line gets %s, and LineAllowance is %s", shippedLineAllowance, LineAllowance)
	}
}

// fileTree is a folder with 300 files in 30 folders.
func fileTree(t *testing.T) string {
	t.Helper()
	root := hostRepo(t)
	var names []string
	for i := range 300 {
		names = append(names, fmt.Sprintf("d%d/f%d.go", i%30, i))
	}
	writeFiles(t, root, names...)
	return root
}

func names(count int) string {
	var b strings.Builder
	for i := range count {
		fmt.Fprintf(&b, " n%d", i)
	}
	return b.String()
}

func judgeWithin(root, line string, step time.Duration) Decision {
	return CommandGate{HardRules: true, Root: root, Time: NewLineTime(ticking(step), LineAllowance)}.EvaluateCommand(line, hostTask())
}

const (
	quick = time.Microsecond
	slow  = LineAllowance / 100 // 100 steps
)

func TestALineIsJudgedWithinOneAllowance(t *testing.T) {
	root := fileTree(t)
	for name, line := range map[string]string{
		"a pattern with many matches": "cat */*.go",
		"many small patterns":         strings.Repeat("cat d1/*.go; ", 60),
		"many commands":               strings.Repeat("true; ", 200) + "true",
		"many names":                  "wc -l" + names(200),
		"names git is given":          "git diff --" + names(200),
		"names of a program":          "gofmt -l" + names(200),
		"a pattern in a substitution": `echo "$(cat */*.go)"`,
		"a pattern in a subshell":     "(cat */*.go)",
		"a pattern for a wrapper":     "nice cat */*.go",
		"the values of a loop":        "for f in" + names(30) + `; do wc -l "$f" */f1.go; done`,
		"after a line it cannot read": "cd d1; cat */*.go",
		"one long word":               "curl -d '[" + strings.Repeat(`"a",`, 200) + `"a"]'`,
	} {
		if d := judgeWithin(root, line, quick); d.Rule == RuleCommandEngineUnavailable {
			t.Errorf("%s, in time: %+v", name, d)
		}
		d := judgeWithin(root, line, slow)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandEngineUnavailable || !strings.Contains(d.Reason, "took longer than it may") {
			t.Errorf("%s, too late: %+v", name, d)
		}
		// A host may soften what the gate cannot read. This was not read.
		if IsUnreadableRule(d.Rule) || len(d.Degraded) > 0 {
			t.Errorf("%s: a host may take this for a line that was judged: %+v", name, d)
		}
	}
}

// What was found stays found.
func TestALateLineKeepsTheRefusalItEarned(t *testing.T) {
	root := fileTree(t)
	writeFiles(t, root, ".env")
	for line, rule := range map[string]RuleID{
		"cat .env; cat */*.go":                       RuleCommandSecretRead,
		"git push --force origin main && cat */*.go": RuleCommandForcePush,
		"echo $(cat .env) && cat */*.go":             RuleCommandSecretRead,
		"cat .env " + names(60):                      RuleCommandSecretRead,
	} {
		if d := judgeWithin(root, line, slow); d.Rule != rule || d.Severity != Hard {
			t.Errorf("%.60s: %+v, want %s", line, d, rule)
		}
	}
}

func TestTheSearchForOtherNamesOfAFileKeepsToTheAllowance(t *testing.T) {
	root := fileTree(t)
	if err := os.Link(filepath.Join(root, "d1", "f1.go"), filepath.Join(root, "other.go")); err != nil {
		t.Skipf("hard links unavailable: %v", err)
	}
	if d := judgeWithin(root, "cat other.go", quick); d.Severity == Hard {
		t.Fatalf("in time: %+v", d)
	}
	if d := judgeWithin(root, "cat other.go", slow); d.Rule != RuleCommandEngineUnavailable {
		t.Errorf("too late: %+v", d)
	}
	write := FileGate{Root: root, HardRules: true, Time: NewLineTime(ticking(slow), LineAllowance)}
	if d := write.EvaluateFileChange("other.go", nil, "", false); d.Severity != Hard || !strings.Contains(d.Reason, "took longer than it may") {
		t.Errorf("a write too late: %+v", d)
	}
}

func TestAPatternOverManyFoldersMatchesWhatGlobMatches(t *testing.T) {
	root := fileTree(t)
	writeFiles(t, root, "d1/deep/a.go", "d2/deep/b.go", "a[1]/x.go", ".hidden/y.go")
	never := func() bool { return false }
	for _, pattern := range []string{
		"*", "*.go", "*/*.go", "d1/*.go", "d?/f1*.go", "*/*/*.go", "*/deep/*", "*/deep", "*/none/*", "none/*", "[da]*/x.go", "*/", ".*/*", "*/*/*/*", "*/[a", "*/none/[a", "[a/*",
	} {
		pattern = root + string(filepath.Separator) + filepath.FromSlash(pattern)
		want, wantErr := filepath.Glob(pattern)
		got, err := globWithin(pattern, never)
		if !slices.Equal(got, want) || (err == nil) != (wantErr == nil) {
			t.Errorf("%s: %d matches (%v), Glob has %d (%v)", pattern, len(got), err, len(want), wantErr)
		}
	}
	read := 0
	if _, err := globWithin(filepath.Join(root, "*", "*.go"), func() bool { read++; return read > 5 }); err != nil || read != 6 {
		t.Errorf("read on after it was told to stop: %d folders, %v", read, err)
	}
}
