package gate

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// longestLine is as long as a command line may be; policy refuses a longer one
// unread.
const longestLine = 128 << 10

// longLine fills a line with words, each made unique by its number, and ends it
// with last.
func longLine(command, word, separator, last string) string {
	var b strings.Builder
	b.WriteString(command)
	for i := 0; ; i++ {
		next := strings.ReplaceAll(word, "#", fmt.Sprint(i)) + separator
		if b.Len()+len(next)+len(last) > longestLine {
			return b.String() + last
		}
		b.WriteString(next)
	}
}

// An agent writes the line, and other requests wait behind it, so the longest
// line there can be has to be answered soon, whatever is in it. The limits are
// far above what each line takes, for a busy machine, and below what it took
// when a pattern was matched by trying every way to spend its `*` and when each
// command of a line asked git by itself. The race detector slows this code
// several times over, so only a run without it holds the limits as written.
func TestTheLongestLineIsJudgedSoon(t *testing.T) {
	root := t.TempDir()
	if err := os.Mkdir(filepath.Join(root, "secrets"), 0o755); err != nil {
		t.Fatal(err)
	}
	// Not credential files by name: they count only when a word names the folder.
	for i := range 400 {
		if err := os.WriteFile(filepath.Join(root, "secrets", fmt.Sprintf("mod%d.go", i)), nil, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	for _, args := range [][]string{{"init", "-q"}, {"add", "-A"}} {
		if out, err := exec.Command("git", append([]string{"-C", root}, args...)...).CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	g := newGateAtRoot(t, root, map[string]string{flags.HarnessPosture: flags.PostureDev})
	longAllowance := lineAllowance
	t.Cleanup(func() { lineAllowance = longAllowance })
	const (
		rm    = "git rm -f -- "
		aimed = "'.e*'"
		// One pattern may be 16 KiB; the path rules refuse a longer one.
		pattern = 8000
		reading = 2 * time.Second  // text alone
		asking  = 20 * time.Second // git is asked too, or the line is thousands of commands
	)
	for _, c := range []struct {
		name  string
		limit time.Duration
		line  string
	}{
		{"one pattern", reading, longLine(rm+"'", "*?", "", "envenvenvenvenvenv'")},
		{"one pattern under its own limit", reading, rm + "'" + strings.Repeat("*?", pattern) + "envenvenvenvenvenv'"},
		{"as many patterns of that length", reading, longLine(rm, "'"+strings.Repeat("*?", pattern)+"envenvenvenvenvenv'", " ", aimed)},
		{"many short patterns", reading, longLine(rm, "'*?*?*?*?*?*?*q#'", " ", aimed)},
		{"sets with no end", reading, longLine(rm+"'", "[", "", "'")},
		{"sets that end far away", reading, longLine(rm+"'", "[", "", "]q'")},
		{"sets that end far away, under the limit", reading, rm + "'" + strings.Repeat("[", 2*pattern) + "]q'"},
		{"many sets", reading, longLine(rm+"'", "[a-z]*", "", "q'")},
		{"many components", reading, longLine(rm+"'", "*/", "", "q'")},
		{"many patterns the shell expands", asking, longLine("rm -f ", "*?*?*?*?*?*?*q#", " ", ".e*")},
		{"many plain names", asking, longLine(rm, "n#", " ", aimed)},
		{"a broad pattern and many names", asking, longLine(rm+"'*' ", "n#", " ", "")},
		{"many git commands", asking, longLine("", rm+"'*q'", "; ", "true")},
		{"many shell commands", asking, longLine("", "rm *q", "; ", "true")},
	} {
		// What aims at .env is refused for that, however slow the machine is.
		// The other lines end with the time a line has.
		lineAllowance = longAllowance
		if !strings.HasSuffix(c.line, aimed) {
			lineAllowance = shippedLineAllowance
		}
		start := time.Now()
		d, err := g.EvaluateCommand(c.line, nil)
		took := time.Since(start)
		if err != nil {
			t.Fatalf("%s: %v", c.name, err)
		}
		t.Logf("%-40s %7d bytes %8s  %s %s", c.name, len(c.line), took.Round(time.Millisecond), d.Action, d.Rule)
		if strings.HasSuffix(c.line, aimed) && d.Rule != policy.RuleSecretPath {
			t.Errorf("%s: a pattern aimed at .env: got %s %s, want path.secret", c.name, d.Action, d.Rule)
		}
		if limit := c.limit * raceSlowdown; took > limit {
			t.Errorf("%s: %d bytes took %s, more than %s", c.name, len(c.line), took, limit)
		}
	}
}
