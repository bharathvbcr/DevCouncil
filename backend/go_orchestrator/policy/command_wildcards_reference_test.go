package policy

import (
	"math/rand/v2"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/fnmatch"
)

// aimedPattern answers for every start of a pattern in one pass. The code below
// it is the plain reading of the same rules, which tries each start and each way
// to spend a `*`, and is far too slow for a long pattern. They must agree.

func agree(t *testing.T, pattern string) bool {
	t.Helper()
	rule, reason := aimedPattern(pattern)
	slowRule, slowReason := slowAimedPattern(pattern)
	if rule != slowRule || reason != slowReason {
		t.Fatalf("%q: got %q %q, want %q %q", pattern, rule, reason, slowRule, slowReason)
	}
	return rule != ""
}

func TestOnePassReadsAPatternAsTryingEveryWayDoes(t *testing.T) {
	t.Parallel()
	pieces := []string{
		"*", "*", "**", "?", "[", "]", "[!", "[^", "[]", "[!]", "[a-z]", "[!a-z]", "[.]", "[^.]", "[:", "[[:punct:]]", "-", "!", "^",
		`\`, `\\`, `\.`, `\*`, `\[`, `\]`, `[\]`, `[a\-z]`, ".", "e", "n", "v", "env", ".env", "E", "i", "d", "_", "rsa", "id_", "key", ".key", "pem",
		"git", ".git", "claude", "agents", ".md", "/", "s", "secrets", "\u017f", "\u212a", "\u0130", "\u00e9", "\xff", "\x00",
	}
	random := rand.New(rand.NewPCG(1, 2))
	const patterns = 60_000
	aimed := 0
	for range patterns {
		var b strings.Builder
		for range 1 + random.IntN(9) {
			b.WriteString(pieces[random.IntN(len(pieces))])
		}
		if agree(t, b.String()) {
			aimed++
		}
	}
	// Built around a real name, so that near misses are as common as hits.
	for range patterns {
		name := strings.TrimPrefix(protectedNames()[random.IntN(len(protectedNames()))].name, anyStem)
		var b strings.Builder
		for i := range len(name) {
			switch random.IntN(8) {
			case 0:
				b.WriteString("*")
			case 1:
				b.WriteString("?")
			case 2:
				b.WriteString(pieces[random.IntN(len(pieces))])
			case 3:
				b.WriteString("[" + name[i:i+1] + "x-z]")
			default:
				b.WriteByte(name[i])
			}
		}
		if agree(t, b.String()) {
			aimed++
		}
	}
	t.Logf("%d of %d patterns are aimed at a protected name", aimed, 2*patterns)
	if aimed < patterns/10 || aimed > 2*patterns*9/10 {
		t.Fatal("nearly all of the patterns have the same answer, so this compares little")
	}
}

// Every pattern of up to five characters over the ones that have a meaning.
func TestOnePassAgreesOnEveryShortPattern(t *testing.T) {
	t.Parallel()
	const alphabet = `*?[]!-\.ei`
	const longest = 5
	var spell func(prefix string)
	spell = func(prefix string) {
		// With the rest of `.env` and `id_rsa` behind it, a set or a dangling
		// backslash decides the answer.
		agree(t, prefix)
		agree(t, prefix+"nv")
		agree(t, prefix+"]d_rsa")
		if len(prefix) < longest {
			for i := range len(alphabet) {
				spell(prefix + alphabet[i:i+1])
			}
		}
	}
	spell("")
}

func TestPositionsOfAProtectedNameFitInAWord(t *testing.T) {
	t.Parallel()
	for _, n := range protectedNames() {
		if len(n.name) == 0 || len(n.name) > 63 {
			t.Errorf("%q is %d bytes: firstStart keeps its positions, and its end, in 64 bits", n.name, len(n.name))
		}
	}
}

func TestPatternAgainstAName(t *testing.T) {
	t.Parallel()
	for _, c := range []struct {
		pattern, name string
		want          bool
	}{
		{".e*", ".env", true}, {".e*", ".netrc", false}, {"?", "", false}, {"[.]env", ".env", true},
		{"[!.]env", ".env", false}, {"[^a]env", ".env", true}, {"[a-z]d", "id", true}, {"[]i]d", "id", true},
		{`\.env`, ".env", true}, {`\*env`, ".env", false}, {"[.env", ".env", true}, {"[[:punct:]]env", ".env", true},
		{"*****************v", ".environment", false}, {"[", "x", true}, {"[!", "x", true},
	} {
		if got := slowGlobMatch(c.pattern, c.name); got != c.want {
			t.Errorf("the reference: %q against %q = %v", c.pattern, c.name, got)
		}
		// Enough is spelled, and it is a credential: only the match decides.
		n := newProtectedName(c.name, RuleSecretPath)
		starts := []patternStart{{first: 'x', spelled: 64, dot: true}}
		if got := n.firstStart(readPattern(c.pattern), starts) == 0; got != c.want {
			t.Errorf("%q against %q = %v", c.pattern, c.name, got)
		}
	}
}

func slowAimedPattern(pattern string) (RuleID, string) {
	for part := range strings.SplitSeq(pattern, "/") {
		n, aimed := slowAimedComponent(part)
		// Git's `*` crosses a slash, so `config*env` reaches `config/.env`.
		for i := 1; !aimed && i < len(part); i++ {
			if part[i] == '*' {
				n, aimed = slowAimedComponent(part[i:])
			}
		}
		if aimed {
			return n.rule, "The pattern `" + pattern + "` can match `" + strings.TrimPrefix(n.name, anyStem) +
				"`, which is protected." + nameTheFiles
		}
	}
	return "", ""
}

func slowAimedComponent(part string) (protectedName, bool) {
	if !hasWildcard(part) {
		return protectedName{}, false
	}
	folded, spelled := fnmatch.Fold(part), slowOrdinaryCharacters(part)
	open := strings.ContainsRune("*?[", rune(part[0]))
	// A dot and nothing else asks for every dotfile.
	dotfiles := part[0] == '.' && spelled == 1
	for _, n := range protectedNames() {
		needed := (len(n.name) + 1) / 2
		switch {
		case open && n.rule != RuleSecretPath:
			continue // `*claude*` is a source file as often as a protected one
		case open:
			needed = len(n.name)/2 + 1
		case n.rule != RuleSecretPath && n.name[0] == '.':
			needed = len(n.name)/2 + 1 // `.g*` is not `.git`
		case n.rule != RuleSecretPath:
			needed = (2*len(n.name) + 2) / 3 // `agent*` is not `AGENTS.md`
		}
		// `*.key` is a key; `*key*` is a keyboard.
		if strings.HasPrefix(n.name, anyStem) && !strings.Contains(part, ".") {
			continue
		}
		if (spelled >= needed || dotfiles) && slowGlobMatch(folded, n.name) {
			return n, true
		}
	}
	return protectedName{}, false
}

func slowOrdinaryCharacters(pattern string) int {
	count := 0
	for pattern != "" {
		switch pattern[0] {
		case '*', '?':
		case '[':
			if _, rest, ok := cutSet(pattern); ok {
				pattern = rest
				continue
			}
		case '\\':
			if len(pattern) > 1 {
				pattern = pattern[1:]
			}
			count++
		default:
			count++
		}
		pattern = pattern[1:]
	}
	return count
}

func slowGlobMatch(pattern, name string) bool {
	for pattern != "" {
		switch pattern[0] {
		case '*':
			pattern = strings.TrimLeft(pattern, "*")
			for i := range len(name) + 1 {
				if slowGlobMatch(pattern, name[i:]) {
					return true
				}
			}
			return false
		case '?':
			if name == "" {
				return false
			}
			pattern, name = pattern[1:], name[1:]
		case '[':
			set, rest, ok := cutSet(pattern)
			if !ok {
				return true
			}
			if name == "" || !setHolds(set, name[0]) {
				return false
			}
			pattern, name = rest, name[1:]
		default:
			if pattern[0] == '\\' && len(pattern) > 1 {
				pattern = pattern[1:]
			}
			if name == "" || pattern[0] != name[0] {
				return false
			}
			pattern, name = pattern[1:], name[1:]
		}
	}
	return name == ""
}

// cutSet splits `[set]rest`. A `]` that comes first belongs to the set.
func cutSet(pattern string) (set, rest string, ok bool) {
	start := 1
	if start < len(pattern) && (pattern[start] == '!' || pattern[start] == '^') {
		start++
	}
	if start < len(pattern) && pattern[start] == ']' {
		start++
	}
	if start > len(pattern) {
		return "", "", false
	}
	end := strings.IndexByte(pattern[start:], ']')
	if end < 0 || strings.Contains(pattern[1:start+end], "[:") {
		return "", "", false
	}
	return pattern[1 : start+end], pattern[start+end+1:], true
}

func setHolds(set string, c byte) bool {
	negated := strings.HasPrefix(set, "!") || strings.HasPrefix(set, "^")
	if negated {
		set = set[1:]
	}
	held := false
	for i := 0; i < len(set); i++ {
		if set[i] == '\\' && i+1 < len(set) {
			i++
		}
		low, high := set[i], set[i]
		if i+2 < len(set) && set[i+1] == '-' {
			high = set[i+2]
			i += 2
		}
		held = held || low <= c && c <= high
	}
	return held != negated
}
