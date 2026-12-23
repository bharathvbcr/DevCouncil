package policy

import (
	"os"
	"path/filepath"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// Moving and repairing worktrees change more than their line says. A move into a
// folder that is there goes inside it. A repair writes the record of the folder
// it is given, and the `.git` file of every worktree the repository has a record
// of. This file answers for those.

// worktreeRepairShape names the shape whose recorded worktrees are asked about.
const worktreeRepairShape = "worktree repair"

const (
	notALinkedWorktree = "Path is not a linked worktree of this repository, so it is not moved."
	moveTargetExists   = "Something is there already, and a move into a folder that exists goes inside it."
	notRepairable      = "Path is not the folder of a linked worktree this repository has a record of."
	repairsAnother     = "Path is a worktree of another repository, and a repair would change that repository."
	repairReplaces     = "The worktree this record belongs to is still in its place, and a repair would put this path in its stead."
	recordsUnread      = "The repository's records of its worktrees could not be read, so what a repair changes was not checked."
	repairFollows      = "A repair rewrites every worktree this repository has a record of, and the `.git` of one of those folders is a link: "
	repairTakes        = "A repair rewrites every worktree this repository has a record of, and one of those folders is now another worktree: "
	repairUnread       = "A repair rewrites every worktree this repository has a record of, and the `.git` file of one of those folders could not be read: "
	repairUnclaimed    = "A repair rewrites every worktree this repository has a record of, and the `.git` file of one of those folders leads to a repository that is not there any more, which may be somebody else's: "
	repairTurnsMain    = "This repository has a record of a worktree with the name of its own git directory, and a repair from here would turn the main checkout into that worktree. Repair the worktree by its path."
	repairStale        = "The `.git` file of this folder leads to a repository that is not there any more, and nothing shows that it was this one."
)

// commonGitDirectory is the git directory root's worktrees share. ok is false
// when root is neither a checkout nor a bare repository.
func (r *hostRequest) commonGitDirectory() (common string, ok bool) {
	if repository, _, ok := readWorktreeIdentity(r.root, false); ok {
		return repository.commonDir, true
	}
	bare, ok := r.resolveHostPath(r.root)
	return bare, ok && isGitDirectory(bare) && isBareRepository(bare)
}

// moveSourceRefusal is why the folder at path is not moved, or "".
func (r *hostRequest) moveSourceRefusal(path string) string {
	common, ok := r.commonGitDirectory()
	if !ok {
		return notALinkedWorktree
	}
	source, ok := resolveWorktreeIdentityInternal(path, false)
	if !ok || source.gitDir == source.commonDir || source.commonDir != common {
		return notALinkedWorktree
	}
	return ""
}

// repairRefusal is why path is not repaired, or "". Git takes the record that
// has the name the folder's `.git` file ends in, whichever repository the file
// leads to, so here it has to lead to that very record, or to have led there.
func (r *hostRequest) repairRefusal(path string) string {
	records, ok := r.worktreeRecords()
	if !ok {
		return notRepairable
	}
	target, ok := gitFileTarget(path)
	if !ok {
		return notRepairable
	}
	record := filepath.Join(records, filepath.Base(target))
	leadsHere := sameFile(target, record)
	if !leadsHere && isGitDirectory(target) {
		return repairsAnother
	}
	holder, ok := recordedWorktree(record)
	if !ok {
		return notRepairable
	}
	if current, ok := gitFileTarget(holder); ok && sameFile(current, record) && !sameFile(holder, path) {
		return repairReplaces
	}
	if !leadsHere && !onceLedTo(path, holder, record) {
		return repairStale
	}
	return ""
}

// rootRepairRefusal is why a repair without a path is not run in the root, or
// "": git then repairs the folder it runs in as well. A linked worktree is judged
// as if it were named. The main checkout of a submodule, or of a repository made
// with --separate-git-dir, has a `.git` file too, and git takes the record with
// the name that file ends in for it.
func (r *hostRequest) rootRepairRefusal() string {
	records, ok := r.worktreeRecords()
	if !ok {
		return recordsUnread
	}
	info, err := os.Lstat(filepath.Join(r.root, ".git"))
	switch {
	case isMissingPathErr(err):
		return "" // a bare repository
	case err != nil:
		return recordsUnread
	case info.IsDir():
		return ""
	}
	target, ok := gitFileTarget(r.root)
	if !ok || !sameFile(target, filepath.Dir(records)) {
		return r.repairRefusal(r.root)
	}
	if _, err := os.Lstat(filepath.Join(records, filepath.Base(target))); !isMissingPathErr(err) {
		return repairTurnsMain
	}
	return ""
}

// evaluateRecordedWorktrees asks about the worktrees a repair rewrites without
// being given them. One whose `.git` file is in order is left alone, one that is
// not there is skipped, and one without the file gets it back. A file that leads
// anywhere else is somebody's, or was: nothing on disk tells a repository that
// was moved from another one that was.
func (g FileGate) evaluateRecordedWorktrees(path HostPath, task *dc.Task, taskID string) Decision {
	refuse := func(reason string) Decision {
		return g.noteHardRules(deny(RuleRestrictedPath, reason, path.Path, taskID))
	}
	records, ok := path.request.worktreeRecords()
	if !ok {
		return refuse(recordsUnread)
	}
	entries, err := os.ReadDir(records)
	if err != nil && !isMissingPathErr(err) {
		return refuse(recordsUnread)
	}
	for _, entry := range entries {
		if path.request.expired() {
			return g.noteHardRules(deny(RuleCommandEngineUnavailable, hostRequestTooSlow, path.Path, taskID))
		}
		record := filepath.Join(records, entry.Name())
		if info, err := os.Stat(filepath.Join(record, "gitdir")); isMissingPathErr(err) || err == nil && info.Size() == 0 {
			continue // git has no folder to write to either
		}
		folder, ok := recordedWorktree(record)
		if !ok {
			return refuse(recordsUnread)
		}
		if _, err := os.Stat(folder); isMissingPathErr(err) {
			continue
		}
		switch info, err := os.Lstat(filepath.Join(folder, ".git")); {
		case isMissingPathErr(err):
		case err != nil:
			return refuse(repairUnread + folder)
		case safefile.IsReparsePoint(info):
			return refuse(repairFollows + folder)
		case !info.IsDir():
			target, ok := gitFileTarget(folder)
			if !ok {
				return refuse(repairUnread + folder)
			}
			if sameFile(target, record) {
				continue
			}
			if isGitDirectory(target) {
				return refuse(repairTakes + folder)
			}
			return refuse(repairUnclaimed + folder)
		}
		place, ok := path.request.locate(folder)
		if !ok {
			return refuse(recordsUnread)
		}
		written := HostPath{Path: folder, Op: path.Op, Role: HostPathWorktree, request: path.request}
		if d, listed := g.hostPathListed(place, written, task); listed {
			return d
		}
	}
	return g.noteHardRules(allow("No recorded worktree is taken from its owner.", path.Path, taskID))
}

// worktreeRecords is the folder git keeps a record of each linked worktree in.
func (r *hostRequest) worktreeRecords() (string, bool) {
	common, ok := r.commonGitDirectory()
	return filepath.Join(common, "worktrees"), ok
}

// recordedWorktree is the folder record says its worktree is in, there or not.
func recordedWorktree(record string) (folder string, ok bool) {
	raw, ok := readBoundedRegularFile(filepath.Join(record, "gitdir"), maxGitMetadataBytes)
	if !ok {
		return "", false
	}
	named, ok := resolveMetadataTarget(record, raw)
	return filepath.Dir(named), ok && filepath.Base(named) == ".git"
}

// onceLedTo reports whether the `.git` file of the worktree at path, which leads
// nowhere now, led to record before something was moved. holder is where record
// says the worktree is. Two moves leave a proof:
//
//   - The worktree alone, with a relative file: read from holder it leads to
//     record. (An absolute one still leads there from anywhere.)
//   - The repository together with the worktree, in a folder that holds both:
//     the file and the record name their old places, and what became of the
//     worktree's, done to the repository's, gives this repository.
//
// A repository moved without its worktree leaves none.
func onceLedTo(path, holder, record string) bool {
	named, ok := gitFileText(path)
	if !ok {
		return false
	}
	if !filepath.IsAbs(filepath.FromSlash(normalizeSlashes(named))) {
		from, ok := resolveMetadataTarget(holder, named)
		return ok && sameFile(from, record)
	}
	oldCommon, name, ok := extractStaleWorktreeAdmin(named)
	if !ok || name != filepath.Base(record) {
		return false
	}
	place, err := safefile.ResolvePath(path)
	if err != nil {
		return false
	}
	from, to := holder, place
	for filepath.Base(from) == filepath.Base(to) && filepath.Dir(from) != from && filepath.Dir(to) != to {
		from, to = filepath.Dir(from), filepath.Dir(to)
	}
	inside, err := filepath.Rel(from, oldCommon)
	return err == nil && filepath.IsLocal(inside) && filepath.Join(to, inside) == filepath.Dir(filepath.Dir(record))
}

// gitFileTarget is where the `.git` file of the checkout at dir leads, there or
// not. ok is false when there is no such file; a `.git` that is a link or a
// folder is none.
func gitFileTarget(dir string) (target string, ok bool) {
	named, ok := gitFileText(dir)
	if !ok {
		return "", false
	}
	return resolveMetadataTarget(dir, named)
}

// gitFileText is what the `.git` file of the checkout at dir names.
func gitFileText(dir string) (named string, ok bool) {
	file := filepath.Join(dir, ".git")
	info, err := os.Lstat(file)
	if err != nil || !info.Mode().IsRegular() || safefile.IsReparsePoint(info) {
		return "", false
	}
	raw, ok := readBoundedRegularFile(file, maxGitMetadataBytes)
	if !ok {
		return "", false
	}
	return strings.CutPrefix(raw, "gitdir: ")
}

// sameFile reports whether a and b are there and the same file.
func sameFile(a, b string) bool {
	first, err := os.Stat(a)
	if err != nil {
		return false
	}
	second, err := os.Stat(b)
	return err == nil && os.SameFile(first, second)
}
