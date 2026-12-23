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

// repairRefusal is why path is not repaired, or "". It reads the folder's `.git`
// file as git does: one that leads to a git directory names its record, and of
// one that leads nowhere only the record's name counts.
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
	if isGitDirectory(target) && !sameFile(target, record) {
		return repairsAnother
	}
	holder, ok := recordedWorktree(record)
	if !ok {
		return notRepairable
	}
	if current, ok := gitFileTarget(holder); ok && sameFile(current, record) && !sameFile(holder, path) {
		return repairReplaces
	}
	return ""
}

// evaluateRecordedWorktrees asks about the worktrees a repair rewrites without
// being given them. One whose `.git` file is in order is left alone, and one
// that is not there is skipped.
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
		if info, err := os.Lstat(filepath.Join(folder, ".git")); err == nil && safefile.IsReparsePoint(info) {
			return refuse(repairFollows + folder)
		}
		if target, ok := gitFileTarget(folder); ok && isGitDirectory(target) {
			if sameFile(target, record) {
				continue
			}
			return refuse(repairTakes + folder)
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

// gitFileTarget is where the `.git` file of the checkout at dir leads, there or
// not. ok is false when there is no such file; a `.git` that is a link or a
// folder is none.
func gitFileTarget(dir string) (target string, ok bool) {
	file := filepath.Join(dir, ".git")
	info, err := os.Lstat(file)
	if err != nil || !info.Mode().IsRegular() || safefile.IsReparsePoint(info) {
		return "", false
	}
	raw, ok := readBoundedRegularFile(file, maxGitMetadataBytes)
	if !ok {
		return "", false
	}
	named, ok := strings.CutPrefix(raw, "gitdir: ")
	if !ok {
		return "", false
	}
	return resolveMetadataTarget(dir, named)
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
