package policy

import (
	"math/rand"
	"reflect"
	"strings"
	"testing"
)

// The readings the position-finding rules ask for skip scans whose result is
// already known: withoutRedirections on a line with no `<` or `>`, the bash
// reading of a line with no `&>`, the joined reading of a line with no
// backslash, withoutSubstitutions on a reading with nothing to cut, the
// computed-subcommand scan of a line with no expansion character, and the
// git-safety patterns on a line that does not say `git`. A shortcut that ever
// answered differently from the scan it skips would change a decision, so
// each one is checked against that scan here, over hand-picked lines and a
// fixed pseudo-random set built from the characters the scans react to.

// fullRedirectionReadings is redirectionReadings with no scan skipped.
func fullRedirectionReadings(text string) []string {
	readings := []string{text}
	add := func(v string) {
		for _, have := range readings {
			if have == v {
				return
			}
		}
		readings = append(readings, v)
	}
	add(withoutRedirectionsScan(text, false))
	add(withoutRedirectionsScan(text, true))
	if joined := withoutLineContinuations(text); joined != text {
		add(withoutRedirectionsScan(joined, false))
		add(withoutRedirectionsScan(joined, true))
	}
	for _, r := range append([]string(nil), readings...) {
		if cut, ok := withoutSubstitutions(r); ok {
			add(cut)
		}
	}
	return readings
}

func shortcutProbeLines() []string {
	lines := []string{
		"", " ", "git push", "git 2>&1 push", "git &>/dev/null push", "git &>>log push", "echo a > b.txt",
		"echo " + strings.Repeat("a", 300) + " > b.txt", "git \\\npush", "git \\ push", "g\\it $(echo push)",
		"git ${x:-push}", "git `echo push`", "cat <(ls) >(tee x)", "cat <<EOF\ngit push\nEOF", "cmd <<-'E'\n\tE",
		"echo '>' \">\" \\>", "echo $'\\x3e' > x", "echo \xff > a", "git \xff\xfe 2>&1 push", "git \xc3", "\xff",
		"echo é 中文 > ñ", "~/bin/git push", "git ~ push", "git [p]ush", "git *", "echo {a,b} &> x",
		"a && b || c; d | e & f", "x=1 git -c a=b push", "sh -c 'git 2>&1 push'", "$((1+2)) $[3]",
	}
	alphabet := []string{"a", "git", " ", "\t", "\n", "\\", "'", "\"", "$", "`", "(", ")", "{", "}", "[", "*", "?",
		"~", "<", ">", "&", "|", ";", "-", "push", "2", "\xff", "\xc3", "é", "EOF", "<<", "&>", "<(", ">(", "$(", "${"}
	rnd := rand.New(rand.NewSource(20261215))
	for i := 0; i < 20000; i++ {
		var b strings.Builder
		for n := rnd.Intn(14); n >= 0; n-- {
			b.WriteString(alphabet[rnd.Intn(len(alphabet))])
		}
		lines = append(lines, b.String())
	}
	return lines
}

func TestReadingShortcutsAnswerAsTheScansTheySkip(t *testing.T) {
	for _, line := range shortcutProbeLines() {
		for _, bash := range []bool{false, true} {
			if got, want := withoutRedirections(line, bash), withoutRedirectionsScan(line, bash); got != want {
				t.Fatalf("withoutRedirections(%q, %v) = %q, the scan gives %q", line, bash, got, want)
			}
		}
		if got, want := redirectionReadings(line), fullRedirectionReadings(line); !reflect.DeepEqual(got, want) {
			t.Fatalf("redirectionReadings(%q) = %q, with no scan skipped %q", line, got, want)
		}
		if got, want := computedGitSubcommand(line), computedGitSubcommandScan(line); got != want {
			t.Fatalf("computedGitSubcommand(%q) = %v, the scan gives %v", line, got, want)
		}
	}
}

func TestGitSafetyPatternsAllNeedTheWordGit(t *testing.T) {
	for _, re := range []string{
		hardResetProtectedRe.String(), forcePushFlagRe.String(), forcePushPlusRefspecRe.String(),
		remotePushRe.String(), protectedBranchPushRe.String(),
	} {
		if !strings.HasPrefix(re, `\bgit\s`) {
			t.Errorf("git-safety pattern %q does not start with the literal git; gitSafetyVariant skips it on lines without git", re)
		}
	}
}
