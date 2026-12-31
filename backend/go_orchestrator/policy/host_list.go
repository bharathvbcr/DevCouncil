package policy

import (
	"context"
	"errors"
	"io/fs"
	"os"
	pathpkg "path"
	"path/filepath"
	"slices"
	"strings"
	"time"
	"unicode"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// This file is the one reading of an enterprise's or a task's forbidden list for
// the paths of a host command. Each path is asked about under every name it has
// (hostPlace), an entry may be relative or absolute, and a path that holds what
// an entry names is refused with it. A question that cannot be answered for
// certain is answered with a refusal.

// The ways a list refuses a path.
const (
	hostListed        = "Path is listed in %s."
	hostHoldsListed   = "Path holds what is listed in %s."
	hostAccentUnclear = "Path and an entry of %s have letters with accents or marks that can be written in more than one way, " +
		"so they cannot be told apart for certain."
	hostFolderUnread   = "Path is a folder that could not be searched for what is listed in %s."
	hostFolderTooLarge = "Path is a folder with too many files to search for what is listed in %s."
	hostFolderTooSlow  = "Path is a folder that took too long to search for what is listed in %s."
	hostFolderPattern  = "Path is a folder, and a pattern in %s may name a file in it; name the files instead."
)

// hostFolderCap is how many entries of a folder are searched before it is
// refused as too large.
var hostFolderCap = 1_000_000

// hostTreeOutputCap is how many bytes of changed file names are read before the
// change is refused as too large: a list that was cut short is not judged. It
// is about a million paths, many more than hostRequestTimeout leaves time for.
var hostTreeOutputCap = 64 << 20

// hostPathListed is the first refusal the enterprise's or the task's list has
// for path, if any.
func (g FileGate) hostPathListed(place hostPlace, path HostPath, task *dc.Task) (Decision, bool) {
	taskID, mt := "", matcherOf(g.Matcher)
	if task != nil {
		taskID = task.ID
	}
	refused := func(list []string, rule RuleID, where string) (Decision, bool) {
		if len(list) == 0 {
			return Decision{}, false
		}
		why := place.listedIn(mt, list, path)
		return g.noteHardRules(deny(rule, strings.ReplaceAll(why, "%s", where), path.Path, taskID)), why != ""
	}
	if d, listed := refused(g.OrgForbiddenChanges, RuleOrgForbiddenChange, orgForbiddenList); listed || task == nil {
		return d, listed
	}
	return refused(task.ForbiddenChanges, RuleForbiddenChange, taskForbiddenList)
}

// evaluateHostTree asks the lists about every file that a reset of the checkout
// to a saved tree would change. With no list there is nothing to ask.
func (g FileGate) evaluateHostTree(path HostPath, task *dc.Task, taskID string) Decision {
	rule := RuleOrgForbiddenChange
	if len(g.OrgForbiddenChanges) == 0 {
		rule = RuleForbiddenChange
		if task == nil || len(task.ForbiddenChanges) == 0 {
			return g.noteHardRules(allow("No list forbids a change.", path.Path, taskID))
		}
	}
	unchecked := func(why string) Decision {
		return g.noteHardRules(deny(rule, "The files this would change could not be checked against the forbidden changes ("+why+").", path.Path, taskID))
	}
	if _, err := os.Lstat(filepath.Join(g.Root, ".git")); err != nil {
		return unchecked("this is not the top folder of a checkout")
	}
	ctx, cancel := context.WithDeadline(context.Background(), path.request.deadline)
	defer cancel()
	git, err := findGit(ctx, g.Root)
	root, noRoot := inFull(g.Root)
	switch {
	case ctx.Err() != nil:
		return unchecked("it took longer than " + hostRequestTimeout.String())
	case err != nil || noRoot != nil:
		return unchecked(gitListedNothing)
	}
	// To tell whether a touched file differs, git passes it through its filter, a
	// program the repository can name. That one is not run, and a file that needs
	// it ends the answer: without it nobody knows whether a reset changes the file.
	filters, err := proc.FilterOverrides(ctx, git, root)
	switch {
	case ctx.Err() != nil:
		return unchecked("it took longer than " + hostRequestTimeout.String())
	case err != nil:
		return unchecked(gitListedNothing)
	}
	args := []string{"-C", root, "-c", "core.fsmonitor=false"}
	for _, arg := range filters {
		if driver, optional := strings.CutSuffix(arg, ".required=false"); optional {
			arg = driver + ".required=true"
		}
		args = append(args, arg)
	}
	// Submodules are named, not looked into.
	cmd := gitCommand(ctx, git, askingGitEnv(), append(args,
		"diff-index", "-z", "--name-only", "--no-renames", "--ignore-submodules=dirty", path.Path, "--")...)
	cmd.WaitDelay = time.Second
	out := &proc.CappedBuffer{Limit: hostTreeOutputCap}
	cmd.Stdout = out
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	switch {
	case timedOut || ctx.Err() != nil:
		return unchecked("it took longer than " + hostRequestTimeout.String())
	case err != nil:
		return unchecked(gitListedNothing)
	case out.Overflowed():
		return unchecked("there are too many of them")
	}
	for name := range strings.SplitSeq(strings.TrimSuffix(out.String(), "\x00"), "\x00") {
		if name == "" {
			continue
		}
		if ctx.Err() != nil {
			return unchecked("it took longer than " + hostRequestTimeout.String())
		}
		file := HostPath{Path: name, Op: path.Op, Role: HostPathWrite, request: path.request}
		if d, listed := g.hostPathListed(path.request.placeInRoot(name), file, task); listed {
			d.Reason = "This would change `" + name + "`. " + d.Reason
			return d
		}
	}
	return g.noteHardRules(allow("No file this changes is in a list.", path.Path, taskID))
}

// hostQuestion is some entries and the names of a path they are asked about.
type hostQuestion struct {
	entries []hostEntry
	names   []hostName
}

func askAbout(entries []hostEntry, names []string) hostQuestion {
	question := hostQuestion{entries: entries}
	for _, name := range unique(names) {
		question.names = append(question.names, newHostName(name))
	}
	return question
}

// listedIn is why list refuses the path, or "".
func (p hostPlace) listedIn(mt matching, list []string, path HostPath) string {
	var checkouts, inRepository []string
	for _, named := range p.names {
		if named.checkout != "" {
			checkouts = append(checkouts, named.checkout)
		}
	}
	ready := path.request.listFor(list, unique(checkouts))
	for _, named := range p.names {
		inRepository = append(inRepository, named.name)
		if named.checkout != "" {
			inRepository = append(inRepository, aliases(ready.spelled[named.checkout], p.above)...)
		}
	}
	onDisk := aliases(ready.spelled[""], p.above)
	for _, way := range p.ways {
		onDisk = append(onDisk, filepath.ToSlash(way))
	}
	questions := []hostQuestion{askAbout(ready.relative, inRepository), askAbout(ready.absolute, onDisk)}

	below := path.Role != HostPathDirectory && !p.isFile
	for _, question := range questions {
		for _, name := range question.names {
			if why := entriesName(mt, question.entries, name, below); why != "" {
				return why
			}
		}
	}
	if path.Role != HostPathWrite || p.folder == "" {
		return ""
	}
	// What a pattern names in a folder is not in the folder's name.
	var open []hostQuestion
	for _, question := range questions {
		for _, name := range question.names {
			if entries := entriesMayNameBelow(mt, question.entries, name); len(entries) > 0 {
				open = append(open, hostQuestion{entries: entries, names: []hostName{name}})
			}
		}
	}
	switch {
	case len(open) == 0:
		return ""
	case path.Op == dc.OpDelete:
		// It deletes what is there, so what is there is asked about.
		return folderHolds(mt, p.folder, open, path.request)
	case holdsNoFileOfThisRepository(p.folder):
		return ""
	default:
		// It writes files that need not be there yet.
		return hostFolderPattern
	}
}

// splitHostList separates the entries that name an absolute path, which the
// write gate has no use for, from the ones relative to a repository. `**/x` also
// means x at the top.
func splitHostList(list []string) (relative, absolute []string) {
	for _, entry := range forbiddenEntries(list) {
		if filepath.IsAbs(filepath.FromSlash(entry)) {
			cleaned := pathpkg.Clean(entry)
			absolute = append(absolute, cleaned)
			if strings.HasSuffix(entry, "/") || strings.HasSuffix(entry, "/.") {
				absolute = append(absolute, pathpkg.Join(cleaned, "**"))
			}
			// A `..` after a link: the place it is as well as the one it spells.
			literal, pattern := cutAtPattern(entry)
			if place, asWritten, ok := withoutDots(filepath.FromSlash(literal)); ok && !asWritten {
				absolute = append(absolute, pathpkg.Join(filepath.ToSlash(place), pattern))
			}
			continue
		}
		relative = append(relative, entry)
		for deep, found := strings.CutPrefix(entry, "**/"); found; deep, found = strings.CutPrefix(deep, "**/") {
			relative = append(relative, deep)
		}
	}
	return relative, absolute
}

// entriesName is why one of entries refuses name, or "". With below, name may be
// a folder, and an entry that spells out something in it counts.
func entriesName(mt matching, entries []hostEntry, name hostName, below bool) string {
	if name.text == "" {
		return ""
	}
	if slices.ContainsFunc(entries, func(entry hostEntry) bool { return entry.whole.matches(mt, name) }) {
		return hostListed
	}
	for _, entry := range entries {
		if below && anyMatches(mt, entry.holds, name) {
			return hostHoldsListed
		}
		if entry.plain == nil || name.plain == nil || !entry.marked && !name.marked {
			continue
		}
		if entry.plain.whole.matches(mt, *name.plain) || below && anyMatches(mt, entry.plain.holds, *name.plain) {
			return hostAccentUnclear
		}
	}
	return ""
}

func anyMatches(mt matching, patterns []hostPattern, name hostName) bool {
	return slices.ContainsFunc(patterns, func(p hostPattern) bool { return p.matches(mt, name) })
}

// entriesMayNameBelow are the entries that could match something in the folder
// name: up to a star or a slash they match the folder.
func entriesMayNameBelow(mt matching, entries []hostEntry, name hostName) []hostEntry {
	folder := newHostName(name.text + "/")
	var may []hostEntry
	for _, entry := range entries {
		if anyMatches(mt, entry.mayHold, folder) {
			may = append(may, entry)
		}
	}
	return may
}

// folderHolds is why the folder at dir is refused for something in it, or "".
// No link is followed.
func folderHolds(mt matching, dir string, questions []hostQuestion, request *hostRequest) string {
	why, seen := "", 0
	errStop := errors.New("search ended")
	err := filepath.WalkDir(dir, func(path string, _ fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if path == dir {
			return nil
		}
		if seen++; seen > hostFolderCap {
			why = hostFolderTooLarge
			return errStop
		}
		if seen%256 == 0 && request.expired() {
			why = hostFolderTooSlow
			return errStop
		}
		below := filepath.ToSlash(path[len(dir):])
		for _, question := range questions {
			if why = entriesName(mt, question.entries, newHostName(question.names[0].text+below), false); why != "" {
				if why == hostListed {
					why = hostHoldsListed
				}
				return errStop
			}
		}
		return nil
	})
	if err != nil && why == "" {
		return hostFolderUnread
	}
	return why
}

// holdsNoFileOfThisRepository reports whether the folder is empty or another
// repository's, as a submodule's is.
func holdsNoFileOfThisRepository(folder string) bool {
	if _, err := os.Lstat(filepath.Join(folder, ".git")); err == nil {
		return true
	}
	entries, err := os.ReadDir(folder)
	return err == nil && len(entries) == 0
}

// ledTo is entry with the links in the part it spells out followed, as an
// absolute entry. ok is false when that changes nothing.
func ledTo(base, entry string) (led string, ok bool) {
	literal, pattern := cutAtPattern(entry)
	if literal == "" || hasDotComponent(literal) {
		return "", false
	}
	written := filepath.Join(base, filepath.FromSlash(literal))
	resolved, ok := resolveExisting(written)
	if !ok || resolved == written {
		return "", false
	}
	return pathpkg.Join(filepath.ToSlash(resolved), pattern), true
}

// cutAtPattern splits entry before its first component that holds a pattern.
func cutAtPattern(entry string) (literal, pattern string) {
	at := strings.IndexAny(entry, "*?[")
	if at < 0 {
		return strings.TrimSuffix(entry, "/"), ""
	}
	slash := strings.LastIndexByte(entry[:at], '/')
	if slash < 0 {
		return "", entry
	}
	return entry[:slash], entry[slash+1:]
}

// joinsLetter reports whether r is written as part of the letter before it: a
// combining mark, or the later part of a Korean syllable.
func joinsLetter(r rune) bool {
	return unicode.Is(unicode.M, r) || r >= 0x1160 && r <= 0x11FF
}

func hasMark(s string) bool { return strings.ContainsFunc(s, joinsLetter) }

// withoutAccents writes every letter that has a mark, or is not ASCII, as one
// and the same character. Two ways to write a name come out equal; so do some
// names that differ, and a caller refuses those too.
func withoutAccents(s string) string {
	out := make([]rune, 0, len(s))
	for _, r := range s {
		switch {
		case joinsLetter(r) && len(out) > 0 && out[len(out)-1] != '/':
			out[len(out)-1] = '\x01'
		case r > unicode.MaxASCII:
			out = append(out, '\x01')
		default:
			out = append(out, r)
		}
	}
	return string(out)
}
