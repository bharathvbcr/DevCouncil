package policy

import (
	"io/fs"
	"os"
	pathpkg "path"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"sync"
	"unicode"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// EvaluateHostPath judges a path that is not a repository file to be written: a
// worktree's own directory, or a directory a sparse checkout keeps. The
// credential, restricted, prompt-input, forbidden and enterprise rules apply
// wherever the directory is. "Outside the root" does not, since a worktree
// usually is, and neither does the plan: no task lists a checkout as a file it
// changes.
func (g FileGate) EvaluateHostPath(path HostPath, task *dc.Task) (d Decision) {
	taskID := ""
	if task != nil {
		taskID = task.ID
	}
	defer failClosed(&d, RulePathEngineUnavailable, path.Path, taskID, g.HardRules)
	path.request = g.requestFor(path)
	refuse := func(rule RuleID, reason string) Decision {
		return g.noteHardRules(deny(rule, reason, path.Path, taskID))
	}
	if _, asWritten, ok := withoutDots(g.Root); !ok || !asWritten {
		return refuse(RuleOutsideRoot, "The checkout's folder is named with a `..` after a link, so where it is was not checked.")
	}
	if path.Role == HostPathWrite {
		if len(g.OrgForbiddenChanges) > 0 || task != nil && len(task.ForbiddenChanges) > 0 {
			if d, listed := g.hostPathListed(path.request.placeInRoot(path.Path), path, task); listed {
				return d
			}
		}
		return g.EvaluateFileChange(path.Path, task, path.Op, false)
	}
	if path.Role == HostPathTree {
		return g.evaluateHostTree(path, task, taskID)
	}
	if path.Role == HostPathRepairRoot {
		if why := path.request.rootRepairRefusal(); why != "" {
			return refuse(RuleRestrictedPath, why)
		}
		return g.noteHardRules(allow("The folder the repair runs in is this repository's.", path.Path, taskID))
	}
	if path.Role == HostPathRecordedWorktrees {
		return g.evaluateRecordedWorktrees(path, task, taskID)
	}
	if hasDotComponent(path.Path) {
		return refuse(dotComponentRule(path.Role), dotComponentReason)
	}
	full := path.Path
	if !filepath.IsAbs(full) {
		full = filepath.Join(g.Root, full)
	}
	place, ok := path.request.locate(full)
	if !ok {
		return refuse(RuleOutsideRoot, "Path could not be resolved, so where it leads was not checked.")
	}
	if place.holdsRoot {
		return refuse(RuleRestrictedPath, "Path is a repository's own directory, or holds this one.")
	}
	// Asked of the whole names, before an exception below lets one past its
	// directory: a list that forbids the directory outranks every exception.
	if d, listed := g.hostPathListed(place, path, task); listed {
		return d
	}
	if path.Role == HostPathVerifyCheckout {
		if !isVerifyCheckoutPath(g.Root, path.Path) {
			return refuse(RuleRestrictedPath, "Path is not a checkout landings are tested in.")
		}
		return g.noteHardRules(allow("Host path is a checkout landings are tested in.", path.Path, taskID))
	}
	if (path.Role == HostPathNewWorktree || path.Role == HostPathMoveTarget) && place.rootInGitDirectory {
		return refuse(RuleRestrictedPath, "A worktree is not made from inside a git directory.")
	}
	existing := path.Role == HostPathWorktree || path.Role == HostPathMovedWorktree || path.Role == HostPathRepairedWorktree
	var names []string
	for _, named := range place.names {
		name := named.name
		if existing && !place.linked {
			name = withoutAgentWorktreeParent(name)
		}
		names = append(names, name)
	}
	for _, name := range unique(names) {
		d := g.EvaluateFileChange(name, task, path.Op, false)
		if d.Blocked() && d.Rule != RuleNoTask && (d.Severity == Hard || d.Rule == RuleForbiddenChange) {
			return d
		}
	}
	// What the command does with it comes last: a protected place is reported as
	// that.
	why := ""
	switch path.Role {
	case HostPathMovedWorktree:
		why = path.request.moveSourceRefusal(full)
	case HostPathRepairedWorktree:
		why = path.request.repairRefusal(full)
	case HostPathMoveTarget:
		if place.above[0].tail == "" {
			why = moveTargetExists
		}
	}
	if why != "" {
		return refuse(RuleRestrictedPath, why)
	}
	return g.noteHardRules(allow("Host path passed the hard rules.", path.Path, taskID))
}

const dotComponentReason = "Path has a `.` or `..` component. What that names depends on the links before it, " +
	"so a host names the path itself."

// dotComponentRule is the rule such a path is refused by: a file of the
// repository might be outside it, a checkout's directory might be a protected one.
func dotComponentRule(role HostPathRole) RuleID {
	if role == HostPathWrite {
		return RuleOutsideRoot
	}
	return RuleRestrictedPath
}

// hasDotComponent reports whether a component of path is "." or "..". Cleaning
// such a path as text and following it on disk can end in different places.
func hasDotComponent(path string) bool {
	for part := range strings.SplitSeq(filepath.ToSlash(path), "/") {
		if part == "." || part == ".." {
			return true
		}
	}
	return false
}

// hostPlace is where a host path is, read from the disk.
type hostPlace struct {
	// ways are the path as written and again after each link on it is followed;
	// the last is where it leads.
	ways []string
	// names are what a rule written for repository paths can be asked about, one
	// for each checkout and git directory each way passes.
	names []placedName
	// above are the directories the path is in, and the path itself if it
	// exists, nearest first.
	above []placedDir
	// linked is whether a link was followed on the way.
	linked bool
	// isFile is whether there is something at the path that is no directory, and
	// folder is the directory a path in the repository names.
	isFile bool
	folder string
	// holdsRoot is whether the path is a repository's main checkout, or a
	// directory the root is in.
	holdsRoot          bool
	rootInGitDirectory bool
}

// placedName is a slash-separated name, and the directory it is relative to
// when that is a checkout.
type placedName struct{ name, checkout string }

// placedDir is an existing directory and the way from it to the path.
type placedDir struct {
	path string
	info fs.FileInfo
	tail string
}

// locate finds the place of full, which is absolute and has no dot
// component. Everything is recognized by what is on disk and compared as files
// are, so another spelling of a directory is the same directory. ok is false
// when a part of the way could not be read.
func (r *hostRequest) locate(full string) (hostPlace, bool) {
	root := r.root
	rootResolved, ok := r.resolveHostPath(root)
	if !ok {
		return hostPlace{}, false
	}
	place := hostPlace{}
	if place.ways, ok = r.waysTo(full); !ok {
		return hostPlace{}, false
	}
	aboveRoot, ok := r.directoriesTo(rootResolved)
	if !ok || len(aboveRoot) == 0 || aboveRoot[0].tail != "" {
		return hostPlace{}, false
	}
	place.rootInGitDirectory = slices.ContainsFunc(aboveRoot, func(dir placedDir) bool {
		return r.gitDirectoryHolds(dir) && !(dir.tail == "" && r.isBareRepository(dir.path))
	})
	resolved := place.ways[len(place.ways)-1]
	written, followed := belowSharedDirectory(root, full), belowSharedDirectory(rootResolved, resolved)
	place.linked = written != followed
	for _, name := range []string{written, followed} {
		place.holdsRoot = place.holdsRoot || name == ""
		place.names = append(place.names, placedName{name: name})
	}
	for _, way := range place.ways {
		if place.above, ok = r.directoriesTo(way); !ok || len(place.above) == 0 {
			return hostPlace{}, false
		}
		place.nameFrom(r, place.above, aboveRoot[0].info)
	}
	if place.above[0].tail == "" {
		place.isFile = !place.above[0].info.IsDir()
		gitDir, err := os.Stat(filepath.Join(resolved, ".git"))
		place.holdsRoot = place.holdsRoot || err == nil && gitDir.IsDir() ||
			slices.ContainsFunc(aboveRoot, func(dir placedDir) bool { return os.SameFile(dir.info, place.above[0].info) })
	}
	return place, true
}

// nameFrom adds the names a path has in the checkouts and git directories of
// dirs, the directories on one way to it. It ends at the root: the rest of the
// way is the root's own, and what is in a checkout is named from that checkout.
func (p *hostPlace) nameFrom(r *hostRequest, dirs []placedDir, root fs.FileInfo) {
	// The part that is not there yet: a git directory by its name alone.
	missing := strings.Split(dirs[0].tail, "/")
	if at := slices.IndexFunc(missing, func(part string) bool { return strings.EqualFold(part, ".git") }); at >= 0 {
		p.names = append(p.names, placedName{name: strings.Join(missing[at:], "/")})
	}
	for _, dir := range dirs {
		if r.gitDirectoryHolds(dir) {
			p.names = append(p.names, placedName{name: pathpkg.Join(".git", dir.tail)})
		}
		if dir.tail == "" {
			continue
		}
		inRoot := os.SameFile(dir.info, root)
		if _, err := r.lstat(filepath.Join(dir.path, ".git")); err == nil || inRoot {
			p.names = append(p.names, placedName{name: dir.tail, checkout: dir.path})
		}
		if inRoot {
			return
		}
	}
}

// placeInRoot is the place of a file or folder a command names in the checkout
// it is asked from. A part that cannot be read is left out: EvaluateFileChange, which is
// asked next, refuses what it cannot resolve.
func (r *hostRequest) placeInRoot(path string) hostPlace {
	root, full := r.root, path
	if !filepath.IsAbs(full) {
		full = filepath.Join(root, full)
	}
	place := hostPlace{ways: []string{filepath.Clean(full)}}
	if ways, ok := r.waysTo(full); ok {
		place.ways = ways
	}
	resolved := place.ways[len(place.ways)-1]
	if dirs, ok := r.directoriesTo(resolved); ok {
		place.above = dirs
	}
	if info, err := r.lstat(full); err == nil {
		place.isFile = !info.IsDir()
		if info.IsDir() {
			place.folder = full
		}
	}
	rootResolved, ok := r.resolveHostPath(root)
	if !ok {
		rootResolved = root
	}
	for _, in := range [][2]string{{root, place.ways[0]}, {rootResolved, resolved}} {
		if rel, err := filepath.Rel(in[0], in[1]); err == nil && rel != "." && filepath.IsLocal(rel) {
			place.names = append(place.names, placedName{name: filepath.ToSlash(rel), checkout: in[0]})
		}
	}
	return place
}

// waysTo lists path as written, and again after each link on it is followed.
// The last has no link left. A link that leads nowhere is not followed by hand:
// ok is false.
func (r *hostRequest) waysTo(path string) (ways []string, ok bool) {
	ways = []string{filepath.Clean(path)}
	for range 64 {
		current := ways[len(ways)-1]
		link, ok := r.firstLink(current)
		if !ok {
			return nil, false
		}
		if link == "" {
			return ways, true
		}
		if _, err := r.stat(link); err != nil {
			return nil, false
		}
		target, _, ok := linkTarget(link)
		if !ok {
			return nil, false
		}
		ways = append(ways, filepath.Join(target, current[len(link):]))
	}
	return nil, false
}

// firstLink is the first part of path that is a link, or "" when none is.
func (r *hostRequest) firstLink(path string) (link string, ok bool) {
	volume := filepath.VolumeName(path)
	for at := len(volume) + 1; at <= len(path); at++ {
		if at < len(path) && !os.IsPathSeparator(path[at]) {
			continue
		}
		info, err := r.lstat(path[:at])
		switch {
		case err != nil:
			return "", isMissingPathErr(err)
		case safefile.IsReparsePoint(info):
			return path[:at], true
		}
	}
	return "", true
}

// resolveHostPath follows every link in path, whose last components need not
// exist yet. ok is false for a link that leads nowhere.
func (r *hostRequest) resolveHostPath(path string) (resolved string, ok bool) {
	ways, ok := r.waysTo(path)
	if !ok {
		return "", false
	}
	return ways[len(ways)-1], true
}

// directoriesTo lists the existing directories resolved is in, itself first
// when it exists.
func (r *hostRequest) directoriesTo(resolved string) ([]placedDir, bool) {
	var dirs []placedDir
	tail := ""
	for current := resolved; ; {
		info, err := r.stat(current)
		switch {
		case err == nil:
			dirs = append(dirs, placedDir{path: current, info: info, tail: tail})
		case !isMissingPathErr(err) || len(dirs) > 0:
			return nil, false
		}
		parent := filepath.Dir(current)
		if parent == current {
			return dirs, true
		}
		tail = pathpkg.Join(filepath.Base(current), tail)
		current = parent
	}
}

// isGitDirectory reports whether dir is a git directory: a repository's, under
// any name, or a linked worktree's private one. One named ".git" counts whatever
// is in it.
func isGitDirectory(dir string) bool {
	if strings.EqualFold(filepath.Base(dir), ".git") {
		info, err := os.Stat(dir)
		return err != nil || info.IsDir()
	}
	has := func(name string) bool {
		_, err := os.Lstat(filepath.Join(dir, name))
		return err == nil
	}
	return has("HEAD") && (has("commondir") || has("objects") && has("refs"))
}

// gitDirectoryHolds reports whether dir is a git directory and what is at its
// tail belongs to it. In a bare repository people keep worktrees beside git's own
// files, so there it does only under one of git's names.
func (r *hostRequest) gitDirectoryHolds(dir placedDir) bool {
	if !once(r.git, dir.path, isGitDirectory) {
		return false
	}
	first, _, _ := strings.Cut(dir.tail, "/")
	return first == "" || !r.isBareRepository(dir.path) || isGitsOwnName(dir.path, first)
}

// gitsOwnName is every name git, or Waylode, gives something in a git directory.
var gitsOwnName = sync.OnceValue(func() *regexp.Regexp {
	return regexp.MustCompile(`(?i)^(?:(?:[a-z_]+_)?head|[a-z_]+_(?:msg|editmsg|mode|rr|log|names|start|terms|run|expected_rev|ancestors_ok|first_parent)|` +
		`auto_merge|.*\.(?:lock|pid|log)|sharedindex\..*|config(?:\.worktree)?|annex|branches|commondir|description|fsmonitor--daemon.*|gitdir|gitpulse|hooks|` +
		`index|info|lfs|locked|logs|modules|objects|packed-refs|rebase-apply|rebase-merge|refs|reftable|rr-cache|sequencer|shallow|svn|waylode|worktrees)$`)
})

// isGitsOwnName reports whether name, in the git directory dir, is one of git's
// or another spelling of one that is there.
func isGitsOwnName(dir, name string) bool {
	if gitsOwnName().MatchString(name) || strings.ContainsFunc(name, func(r rune) bool { return unicode.Is(unicode.Cf, r) }) {
		return true
	}
	at, err := os.Stat(filepath.Join(dir, name))
	if err != nil {
		return !isMissingPathErr(err)
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return true
	}
	return slices.ContainsFunc(entries, func(entry fs.DirEntry) bool {
		info, err := os.Stat(filepath.Join(dir, entry.Name()))
		return err == nil && gitsOwnName().MatchString(entry.Name()) && os.SameFile(info, at)
	})
}

func (r *hostRequest) isBareRepository(dir string) bool { return once(r.bare, dir, isBareRepository) }

// isBareRepository reports whether the git directory dir says it is a bare
// repository. One named ".git" belongs to the checkout around it.
func isBareRepository(dir string) bool {
	if strings.EqualFold(filepath.Base(dir), ".git") {
		return false
	}
	bare := false
	for _, name := range []string{"config", "config.worktree"} {
		raw, ok := readBoundedRegularFile(filepath.Join(dir, name), 1<<20)
		if !ok {
			continue
		}
		section := ""
		for line := range strings.Lines(raw) {
			line = strings.TrimSpace(line)
			if header, rest, found := strings.Cut(line, "]"); found && strings.HasPrefix(header, "[") {
				section, line = strings.ToLower(strings.TrimSpace(header[1:])), strings.TrimSpace(rest)
			}
			if at := strings.IndexAny(line, "#;"); at >= 0 {
				line = line[:at]
			}
			key, value, hasValue := strings.Cut(line, "=")
			if section != "core" || !strings.EqualFold(strings.TrimSpace(key), "bare") {
				continue
			}
			switch strings.ToLower(strings.Trim(strings.TrimSpace(value), `"`)) {
			case "true", "yes", "on", "1":
				bare = true
			default:
				bare = !hasValue
			}
		}
	}
	return bare
}

// verifyScratch is where, inside a repository's common git directory, Waylode
// keeps the checkouts it tests a landing in before the branch moves. They are
// there on purpose: an agent may not write in the git directory, so it cannot
// change what is being tested.
const verifyScratch = "gitpulse/verify-scratch"

// verifyCheckoutShape names the shapes that are accepted only in one of them.
const verifyCheckoutShape = "verify checkout reset"

// verifyCheckoutName is every name Waylode gives one. It numbers them from 1
// and never pads.
var verifyCheckoutName = sync.OnceValue(func() *regexp.Regexp {
	return regexp.MustCompile(`^worktree(?:-(?:slot-)?[1-9][0-9]{0,2})?$`)
})

// makesVerifyCheckout reports whether argv is, word for word, the command that
// makes one of those checkouts: `git worktree add --detach <path> <commit id>`.
func makesVerifyCheckout(root string, argv []string) bool {
	return len(argv) == 6 && slices.Equal(argv[:4], []string{"git", "worktree", "add", "--detach"}) &&
		isObjectID(argv[5]) && isVerifyCheckoutPath(root, argv[4])
}

// isVerifyCheckoutPath reports whether path is where one of those checkouts
// belongs in root's own repository, whether or not it is there yet. It is
// compared as it resolves, so a link anywhere below the git directory, or
// another spelling of a name, is not one.
func isVerifyCheckoutPath(root, path string) bool {
	name := filepath.Base(path)
	if !filepath.IsAbs(path) || hasDotComponent(path) || filepath.Clean(path) != filepath.FromSlash(path) ||
		!verifyCheckoutName().MatchString(name) {
		return false
	}
	disk := newHostRequest(root)
	common, ok := disk.commonGitDirectory()
	if !ok {
		return false
	}
	resolved, ok := disk.resolveHostPath(path)
	return ok && resolved == filepath.Join(common, filepath.FromSlash(verifyScratch), name)
}

// isVerifyCheckout reports whether root is one of those checkouts, registered
// with the repository whose git directory it is in.
func isVerifyCheckout(root string) bool {
	repository, ok := resolveWorktreeIdentityInternal(root, false)
	return ok && repository.gitDir != repository.commonDir && isVerifyCheckoutPath(root, root)
}

// belowSharedDirectory is the part of full below the deepest directory it
// shares with root, slash-separated. Empty when full is root or one of its
// parents.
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
