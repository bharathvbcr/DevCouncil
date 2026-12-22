package policy

import (
	"fmt"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"sync"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// Host commands are the git command lines an embedding host builds and runs
// itself, on its own user's behalf: Waylode landing a branch, taking back a
// worktree it made, applying a stash. The ladder refuses most of them, rightly,
// when an agent types them: raw plumbing skips the hooks, and a stash or a
// worktree removal can destroy work nobody judged. A host that wraps those
// commands in its own checks is a different caller, and this file is the closed
// list of what it may ask for.
//
// Nothing here is reachable from a command line. EvaluateCommand never reads
// this table, so a line an agent types is judged exactly as before. The one way
// in is EvaluateHostCommand, which a host plane calls with the argv it is about
// to run, after the ordinary ladder has refused the same words. An argv that
// fits no shape is reported as unmatched and the ordinary refusal stands.
//
// To add a shape, add a line to hostShapes and a case to TestHostShapes.

// A pattern is a git argv without its "git", written with these forms:
//
//	word          that word, exactly
//	<kind>        one value, checked by hostSlots[kind]
//	--opt=<kind>  a value after a fixed prefix, in one word
//	<kind>...     one or more values
//	[ a | b ]     nothing, or one of the alternatives
//	{ a | b }     one of the alternatives
var hostShapes = []hostShape{
	// Worktrees.
	{"worktree add", "worktree add [ --relative-paths ] [ --no-checkout ] [ -b <branch> | --detach ] <new-worktree> [ <rev> ]", dc.OpWrite},
	{"worktree remove", "worktree remove [ --force ] <worktree>", dc.OpDelete},
	{"worktree remove", "worktree remove -- <worktree>", dc.OpDelete},
	{"worktree lock", "worktree lock [ --reason <text> ] <worktree>", dc.OpWrite},
	{"worktree unlock", "worktree unlock <worktree>", dc.OpWrite},
	{"worktree prune", "worktree prune --expire now", dc.OpWrite},
	{"sparse checkout", "sparse-checkout init --cone", dc.OpWrite},
	{"sparse checkout", "sparse-checkout set --cone -- <directory>...", dc.OpWrite},

	// Landing.
	{"merge preview", "merge-tree --write-tree --name-only --no-messages -z <oid> <oid>", dc.OpWrite},
	{"merge commit", "commit-tree <oid> -p <oid> [ -p <oid> ] -m <text>", dc.OpWrite},
	{"hook list", "hook list <event>", dc.OpWrite},
	{"index refresh", "update-index -q --refresh", dc.OpWrite},
	{"checkout advance", "read-tree -m -u <oid> <oid>", dc.OpWrite},
	// Without --ref-action=print, replay moves the branch itself. With it, it
	// writes objects and prints the update; a merge driver is the one program it
	// can start, as merge-tree can.
	{"rebase preview", "replay --ref-action=print --onto <oid> <branch-commits>", dc.OpWrite},

	// Refs. An update names its ref in full, or HEAD without following it.
	{"ref update", "update-ref <full-ref> [ <oid> [ <oid> ] ]", dc.OpWrite},
	{"ref update", "update-ref --no-deref HEAD <oid>", dc.OpWrite},
	{"ref delete", "update-ref -d <host-ref>", dc.OpWrite},
	{"ref transaction", "update-ref --stdin", dc.OpWrite},

	// Undo and checkpoint restore.
	{"tree restore", "read-tree --reset -u <restore-rev>", dc.OpWrite},
	{"stash", "stash create", dc.OpWrite},
	{"stash", "stash push [ -u ] [ --keep-index ] [ -m <text> ] [ -- :(literal)<file>... ]", dc.OpWrite},
	{"stash", "stash apply [ --index ] <oid>", dc.OpWrite},
	{"stash", "stash { pop | drop } <stash-entry>", dc.OpWrite},
	{"bisect reset", "bisect reset", dc.OpWrite},
	{"mailbox action", "am { --abort | --continue | --skip }", dc.OpWrite},

	// Saving a resolved conflict, and paths spelled so no character in them is
	// a pattern.
	{"conflict save", "hash-object -w { --no-filters | --path=<file> } --stdin", dc.OpWrite},
	{"conflict save", "update-index -z --index-info", dc.OpWrite},
	{"merge tool", "mergetool --no-prompt -- <path>", dc.OpWrite},
	{"file restore", "restore [ --source <restore-source> ] -- :(literal)<file>", dc.OpWrite},
	{"conflict side", "checkout { --ours | --theirs } -- :(literal)<file>...", dc.OpWrite},
	{"file removal", "rm { -f | -r -q } -- :(literal)<file>...", dc.OpDelete},
	{"file removal", "clean -f -d -q -- :(literal)<file>", dc.OpDelete},

	// Remotes. A push that rewrites or deletes names the remote and one
	// branch, and never a protected one.
	{"force push", "push --force-with-lease --force-if-includes [ -u ] <remote> <unprotected-branch>", dc.OpWrite},
	{"remote branch delete", "push <remote> --delete <unprotected-branch>", dc.OpWrite},

	// Settings, each key with the values it may take.
	{"setting", "config --local pull.rebase { true | false | merges | interactive }", dc.OpWrite},
	{"setting", "config --local fetch.prune { true | false }", dc.OpWrite},
	{"setting", "config --local core.autocrlf { true | false | input }", dc.OpWrite},
	{"setting", "config --local rerere.enabled { true | false }", dc.OpWrite},
	{"setting", "config --local --unset-all { pull.rebase | fetch.prune | core.autocrlf | rerere.enabled | user.name | user.email }", dc.OpWrite},
	{"identity", "config { --local | --global } user.name <person>", dc.OpWrite},
	{"identity", "config { --local | --global } user.email <email>", dc.OpWrite},
	{"push address", "config --unset-all remote.<remote>.pushurl", dc.OpWrite},
	{"repository tuning", "config --local { core.untrackedCache | core.fsmonitor } true", dc.OpWrite},
	{"repository tuning", "maintenance start", dc.OpWrite},
	{"repository tuning", "commit-graph write --reachable --changed-paths", dc.OpWrite},

	// Submodules and LFS.
	{"submodule", "submodule update --init [ --recursive ] [ -- <path> ]", dc.OpWrite},
	{"submodule", "submodule sync [ --recursive ] [ -- <path> ]", dc.OpWrite},
	{"submodule", "submodule deinit [ --force ] -- <path>", dc.OpDelete},
	{"lfs pull", "lfs pull", dc.OpWrite},
}

// hostShape is one line of the table. op is what the command does to the paths
// it names.
type hostShape struct {
	name    string
	pattern string
	op      dc.Operation
}

// hostWaivedRules are the refusals a shape stands in for: each says "a git
// command of this form is not allowed", which is the question the table
// answers. Every other refusal is about what the command touches or about what
// the gate could not read, and no shape answers those.
var hostWaivedRules = []RuleID{
	RuleCommandBypassFlag,
	RuleCommandGitReadArgument,
	RuleCommandForcePush,
	RuleCommandRemotePush,
	RuleMalformedPath,
}

// HostCommandMayWaive reports whether rule refuses the form of a git command,
// so a host command that fits a shape may be judged by the shape instead.
func HostCommandMayWaive(rule RuleID) bool {
	return slices.Contains(hostWaivedRules, rule)
}

// HostPathRole is how a host command uses a path it names.
type HostPathRole int

const (
	// HostPathWrite is a repository path the command changes. It is judged as
	// a direct write to that path is, task scope included.
	HostPathWrite HostPathRole = iota
	// HostPathNewWorktree is the directory a new checkout is made in.
	HostPathNewWorktree
	// HostPathWorktree is an existing linked worktree.
	HostPathWorktree
	// HostPathDirectory is a directory a sparse checkout keeps. Nothing in it
	// is changed, so scope does not apply; the hard rules do.
	HostPathDirectory
)

// HostPath is a path a host command names.
type HostPath struct {
	Path string
	Op   dc.Operation
	Role HostPathRole
}

// HostPathJudge judges one path a host command names.
type HostPathJudge func(HostPath) Decision

// EvaluateHostCommand judges argv, a command the embedding host built and is
// about to run, against the closed table of shapes. command is the same line
// as the ordinary ladder read it.
//
// shape names the one that fits. It is empty when argv is not exactly the words
// of command, or fits none: the caller then answers with the ordinary decision,
// and must not read the returned one.
//
// A match replaces only the refusals HostCommandMayWaive names. Every path the
// command names goes to judge, and a refusal there is the answer. What remains
// is the allowlist rung, unchanged: a host command is no more on a task's
// allowlist than any other, so a caller enforcing one still refuses it.
func (g CommandGate) EvaluateHostCommand(command string, argv []string, task *dc.Task, judge HostPathJudge) (d Decision, shape string) {
	taskID := ""
	if task != nil {
		taskID = task.ID
	}
	shape, paths, ok := matchHostCommand(argv)
	if !ok || !sameWords(command, argv) {
		return Decision{}, ""
	}
	defer failClosed(&d, RuleCommandEngineUnavailable, command, taskID, g.HardRules)
	normalized := NormalizeAllowlistCommandInRoot(command, g.Root)
	// Every path is judged, and a hard refusal outranks a soft one that came
	// first, so a credential late in a long line is reported as itself.
	var refused *Decision
	for _, path := range paths {
		if judge == nil {
			return g.noteHardRules(deny(RuleCommandEngineUnavailable,
				"This host command names a path and no judge was provided for it.", normalized, taskID)), shape
		}
		if verdict := judge(path); verdict.Blocked() {
			verdict.Reason = fmt.Sprintf("Host command (%s) names a path the write gate refuses (%s): %s",
				shape, path.Path, verdict.Reason)
			if verdict.Severity == Hard {
				return verdict, shape
			}
			if refused == nil {
				refused = &verdict
			}
		}
	}
	if refused != nil {
		return *refused, shape
	}
	d = g.matchAllowlists(command, collapseSpaces(command), normalized, task, taskID)
	d.Reason = "Host command (" + shape + "): " + d.Reason
	return d, shape
}

// EvaluateHostPath judges a path that is not a repository file to be written: a
// worktree's own directory, or a directory a sparse checkout keeps. The
// credential, restricted, prompt-input, forbidden and enterprise rules apply
// wherever the directory is. "Outside the root" does not, since a worktree
// usually is, and neither does the plan: no task lists a checkout as a file it
// changes.
func (g FileGate) EvaluateHostPath(path HostPath, task *dc.Task) Decision {
	taskID := ""
	if task != nil {
		taskID = task.ID
	}
	if path.Role == HostPathWrite {
		return g.EvaluateFileChange(path.Path, task, path.Op, false)
	}
	full := path.Path
	if !filepath.IsAbs(full) {
		full = filepath.Join(g.Root, full)
	}
	// Judged as written and as it resolves, so neither a link to a protected
	// directory nor a protected name that links elsewhere passes.
	// A name inside the root that a link takes out of it is refused as outside
	// the root, which is the write gate's own answer about it.
	named := []string{belowSharedDirectory(g.Root, full)}
	root, rootOK := resolveExisting(g.Root)
	resolved, resolvedOK := resolveExisting(full)
	if !rootOK || !resolvedOK {
		return g.noteHardRules(deny(RuleOutsideRoot,
			"Path could not be resolved, so where it leads was not checked.", path.Path, taskID))
	}
	linked := belowSharedDirectory(root, resolved) != named[0]
	if linked {
		named = append(named, belowSharedDirectory(root, resolved))
	}
	for _, name := range named {
		if name == "" {
			return g.noteHardRules(deny(RuleRestrictedPath,
				"Path is this repository's own directory or holds it.", path.Path, taskID))
		}
		if path.Role == HostPathWorktree && !linked {
			name = withoutAgentWorktreeParent(name)
		}
		d := g.EvaluateFileChange(name, task, path.Op, false)
		if d.Blocked() && d.Rule != RuleNoTask && (d.Severity == Hard || d.Rule == RuleForbiddenChange) {
			return d
		}
	}
	return g.noteHardRules(allow("Host path passed the hard rules.", path.Path, taskID))
}

// belowSharedDirectory is the part of full below the deepest directory it
// shares with root, slash-separated: what a rule written for repository paths
// can be asked about. Empty when full is root or one of its parents.
func belowSharedDirectory(root, full string) string {
	rel, err := filepath.Rel(filepath.Clean(root), filepath.Clean(full))
	if err != nil {
		rel = strings.TrimPrefix(filepath.Clean(full), filepath.VolumeName(full))
	}
	parts := strings.FieldsFunc(filepath.ToSlash(rel), func(r rune) bool { return r == '/' })
	for len(parts) > 0 && (parts[0] == ".." || parts[0] == ".") {
		parts = parts[1:]
	}
	return strings.Join(parts, "/")
}

// agentWorktreeParent is where Claude Code keeps the worktrees it makes.
const agentWorktreeParent = ".claude/worktrees/"

// withoutAgentWorktreeParent drops agentWorktreeParent from a worktree directly
// inside it. Everything else under .claude is agent configuration and stays
// restricted, but a checkout there is a checkout, and git removes or locks only
// a directory it has registered as one. A link there is not a checkout there, so
// EvaluateHostPath does not ask this about one.
func withoutAgentWorktreeParent(path string) string {
	name, found := strings.CutPrefix(path, agentWorktreeParent)
	if !found || name == "" || strings.Contains(name, "/") {
		return path
	}
	return name
}

// sameWords reports whether command is one simple command whose words are argv,
// each word meaning itself: nothing chained, redirected, substituted or expanded.
func sameWords(command string, argv []string) bool {
	if len(command) > maxCommandBytes || len(SplitCommandChain(command)) != 1 || withoutRedirections(command) != command {
		return false
	}
	words := shellWords(command)
	if len(words) != len(argv) {
		return false
	}
	for i, word := range words {
		if word.expands || word.text != argv[i] {
			return false
		}
	}
	return true
}

// matchHostCommand finds the shape argv fits and the paths it names.
func matchHostCommand(argv []string) (shape string, paths []HostPath, ok bool) {
	if len(argv) < 2 || argv[0] != "git" {
		return "", nil, false
	}
	patterns := hostPatterns()
	for i, candidate := range hostShapes {
		var found []HostPath
		if patterns[i].match(argv[1:], nil, func(rest []string, named []HostPath) bool {
			found = named
			return len(rest) == 0
		}) {
			for k := range found {
				found[k].Op = candidate.op
			}
			return candidate.name, found, true
		}
	}
	return "", nil, false
}

// hostSlot is a kind of value: what it may be, and the part it plays when it
// is a path.
type hostSlot struct {
	valid func(string) bool
	path  bool
	role  HostPathRole
}

// hostSlots checks each value itself. A host sends values it has already
// checked, and this does not rely on that: every kind that stands where git
// could read an option refuses a leading dash.
var hostSlots = map[string]hostSlot{
	"oid":                {valid: isObjectID},
	"rev":                {valid: func(s string) bool { return isObjectID(s) || isRefName(s) }},
	"branch":             {valid: isRefName},
	"unprotected-branch": {valid: isUnprotectedBranch},
	"remote":             {valid: isRefName},
	"full-ref":           {valid: isFullRef},
	"host-ref":           {valid: isHostRef},
	"branch-commits":     {valid: isBranchCommits},
	"restore-rev":        {valid: isRestorePoint},
	"restore-source":     {valid: func(s string) bool { return isObjectID(strings.TrimSuffix(s, "^")) }},
	"stash-entry":        {valid: func(s string) bool { return stashEntry().MatchString(s) }},
	"event":              {valid: func(s string) bool { return hookEvent().MatchString(s) }},
	"text":               {valid: func(s string) bool { return !strings.ContainsRune(s, 0) }},
	"person":             {valid: isPersonName},
	"email":              {valid: isEmail},
	"path":               {valid: isPathOperand, path: true, role: HostPathWrite},
	"file":               {valid: isFileName, path: true, role: HostPathWrite},
	"directory":          {valid: isPathOperand, path: true, role: HostPathDirectory},
	"new-worktree":       {valid: isWorktreePath, path: true, role: HostPathNewWorktree},
	"worktree":           {valid: isWorktreePath, path: true, role: HostPathWorktree},
}

var (
	objectID   = sync.OnceValue(func() *regexp.Regexp { return regexp.MustCompile(`^(?:[0-9a-f]{40}|[0-9a-f]{64})$`) })
	stashEntry = sync.OnceValue(func() *regexp.Regexp { return regexp.MustCompile(`^stash@\{[0-9]{1,9}\}$`) })
	hookEvent  = sync.OnceValue(func() *regexp.Regexp { return regexp.MustCompile(`^[a-z][a-z0-9-]*$`) })
)

func isObjectID(s string) bool { return objectID().MatchString(s) }

// isRefName holds a name to git's check-ref-format rules, and refuses the
// characters that would make it a refspec, a revision expression or an option.
func isRefName(s string) bool {
	if s == "" || len(s) > 1024 || strings.HasPrefix(s, "-") || strings.HasPrefix(s, "+") ||
		strings.Contains(s, "..") || strings.Contains(s, "@{") || s == "@" || strings.HasSuffix(s, ".") ||
		strings.ContainsAny(s, " ~^:?*[\\") || hasControl(s) {
		return false
	}
	for part := range strings.SplitSeq(s, "/") {
		if part == "" || strings.HasPrefix(part, ".") || strings.HasSuffix(part, ".lock") {
			return false
		}
	}
	return true
}

// hostRefPrefixes are the namespaces the host keeps its own refs in.
var hostRefPrefixes = []string{"refs/gitpulse/", "refs/waylode/"}

func isHostRef(s string) bool {
	return isRefName(s) && slices.ContainsFunc(hostRefPrefixes, func(prefix string) bool {
		return strings.HasPrefix(s, prefix)
	})
}

// isRestorePoint is a tree the host may put back over a checkout: a commit it
// resolved to its full id, or a turn checkpoint of its own. A restore discards
// what is in the checkout, so nothing that can be somebody's branch is one.
func isRestorePoint(s string) bool {
	return isObjectID(s) || isRefName(s) && strings.HasPrefix(s, "refs/gitpulse/turns/")
}

func isFullRef(s string) bool {
	return isHostRef(s) || isRefName(s) && strings.HasPrefix(s, "refs/heads/")
}

// isBranchCommits is the commits a branch has on top of one commit:
// `<oid>..refs/heads/<branch>`, both ends in full.
func isBranchCommits(s string) bool {
	base, branch, found := strings.Cut(s, "..")
	return found && isObjectID(base) && isRefName(branch) && strings.HasPrefix(branch, "refs/heads/")
}

// isUnprotectedBranch is a branch a push may rewrite or delete. It is a branch
// name and not a ref path, so a protected branch has one spelling to refuse:
// git reads `heads/main` and `refs/heads/main` as main too.
func isUnprotectedBranch(s string) bool {
	space, _, _ := strings.Cut(strings.ToLower(s), "/")
	return isRefName(s) && !slices.Contains([]string{"refs", "heads", "tags", "remotes"}, space) &&
		!strings.EqualFold(s, "HEAD") && !isProtectedBranchRef(s)
}

func isPersonName(s string) bool {
	return s != "" && len(s) <= 1024 && !strings.HasPrefix(s, "-") && !strings.ContainsAny(s, "<>") && !hasControl(s)
}

func isEmail(s string) bool {
	at := strings.LastIndexByte(s, '@')
	return isPersonName(s) && at > 0 && at < len(s)-1 && !strings.ContainsAny(s, " \t")
}

// isPathOperand is a repository path as git reads an operand: not an option,
// not pathspec magic, which a pattern spells out itself where it means it, and
// not a wildcard, which could reach a path nobody judged. A name that holds one
// of those characters is written behind `:(literal)`.
func isPathOperand(s string) bool {
	return s != "" && !strings.HasPrefix(s, "-") && !strings.HasPrefix(s, ":") &&
		!strings.ContainsAny(s, `*?[\`) && !hasControl(s)
}

// isFileName is a repository path behind a prefix that already says it is one
// (`:(literal)`, `--path=`), where git takes every character as itself.
func isFileName(s string) bool { return s != "" && !hasControl(s) }

func isWorktreePath(s string) bool { return filepath.IsAbs(s) && !hasControl(s) }

func hasControl(s string) bool {
	return strings.ContainsFunc(s, func(r rune) bool { return r < 0x20 || r == 0x7f })
}

// hostPatterns are hostShapes' patterns, parsed once.
var hostPatterns = sync.OnceValue(func() []hostSequence {
	out := make([]hostSequence, len(hostShapes))
	for i, shape := range hostShapes {
		sequence, rest := parseHostSequence(strings.Fields(shape.pattern))
		if len(rest) != 0 {
			panic("policy: unbalanced host pattern: " + shape.pattern)
		}
		out[i] = sequence
	}
	return out
})

type hostSequence []hostTerm

// hostTerm is one term of a pattern: a word, a value, or alternatives.
type hostTerm struct {
	word           string
	prefix, suffix string
	slot           *hostSlot
	many           bool
	choices        []hostSequence
	optional       bool
}

func parseHostSequence(tokens []string) (sequence hostSequence, rest []string) {
	for len(tokens) > 0 {
		switch token := tokens[0]; token {
		case "|", "]", "}":
			return sequence, tokens
		case "[", "{":
			closer := map[string]string{"[": "]", "{": "}"}[token]
			term := hostTerm{optional: token == "["}
			for tokens[0] != closer {
				var choice hostSequence
				choice, tokens = parseHostSequence(tokens[1:])
				if len(tokens) == 0 {
					panic("policy: unclosed host pattern group")
				}
				term.choices = append(term.choices, choice)
			}
			sequence, tokens = append(sequence, term), tokens[1:]
		default:
			sequence, tokens = append(sequence, parseHostWord(token)), tokens[1:]
		}
	}
	return sequence, nil
}

func parseHostWord(token string) hostTerm {
	body, many := strings.CutSuffix(token, "...")
	prefix, after, found := strings.Cut(body, "<")
	if !found {
		return hostTerm{word: token}
	}
	kind, suffix, closed := strings.Cut(after, ">")
	slot, known := hostSlots[kind]
	if !closed || !known {
		panic("policy: unknown host pattern value: " + token)
	}
	return hostTerm{prefix: prefix, suffix: suffix, slot: &slot, many: many}
}

// match tries the sequence against the front of argv and hands what is left to
// next, which answers for the rest of the pattern.
func (s hostSequence) match(argv []string, paths []HostPath, next func([]string, []HostPath) bool) bool {
	if len(s) == 0 {
		return next(argv, paths)
	}
	term := s[0]
	tail := func(rest []string, paths []HostPath) bool { return s[1:].match(rest, paths, next) }
	if term.choices != nil {
		for _, choice := range term.choices {
			if choice.match(argv, paths, tail) {
				return true
			}
		}
		return term.optional && tail(argv, paths)
	}
	if len(argv) == 0 {
		return false
	}
	if term.slot == nil {
		return argv[0] == term.word && tail(argv[1:], paths)
	}
	value, ok := strings.CutPrefix(argv[0], term.prefix)
	if ok {
		value, ok = strings.CutSuffix(value, term.suffix)
	}
	if !ok || !term.slot.valid(value) {
		return false
	}
	if term.slot.path {
		paths = append(slices.Clip(paths), HostPath{Path: value, Role: term.slot.role})
	}
	if term.many && s.match(argv[1:], paths, next) {
		return true
	}
	return tail(argv[1:], paths)
}
