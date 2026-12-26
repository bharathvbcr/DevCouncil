package proc

import (
	"context"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"time"
)

// OutsideProgram is a program SearchOutside found.
type OutsideProgram struct {
	// Path is where the program was found. It may be a link, checked to its end:
	// some programs go by the name they are started with.
	Path string
	// SearchPath is PATH with only the folders that were let through, for the
	// environment of the program: what it starts by name comes from there too.
	SearchPath string
}

// SearchOutside finds name in the first folder of path, a list like PATH, that is
// outside the repositories roots are in. LookPathOutside, which has the same
// boundary, stops at the first program of that name and refuses it; this one goes
// on, for a caller that needs an answer from a program the repository did not
// choose.
//
// A folder is left out when it, or any link on the way to it or to the program,
// lies in the repository's top (see repositoryTop) or in another checkout of the
// same repository: the main one or a linked worktree. Which those are is read
// from files, and what they do not tell counts against the folder: a checkout
// nobody can place is left out, and where that is a root's own, every checkout.
// A checkout that has lost its .git looks like any other folder and only the
// repository's records name it. So where those cannot all be read, a folder
// counts only when nothing on the way to it is the user's to change: nobody's
// checkout is there.
// Entries that are not absolute are left out as well. A folder in a checkout of
// another repository, a home directory kept in git for one, is outside.
//
// An empty root is the working directory. A root in no repository is a top of
// its own, and nothing is outside of the file system's. No root at all is an
// error: a caller without a project has nothing to stay out of, and an ordinary
// search does. The error is ErrRepositoryLocal when
// name was only found, or could only have been, in what was left out, a
// WorktreesUnreadError where records that could not be read had a part in it, and
// exec.ErrNotFound when there is none. ctx is asked before each folder.
func SearchOutside(ctx context.Context, name, path string, roots ...string) (OutsideProgram, error) {
	if name == "" || filepath.Base(name) != name {
		return OutsideProgram{}, fmt.Errorf("%q is not the name of a program", name)
	}
	if len(roots) == 0 {
		return OutsideProgram{}, fmt.Errorf("no root to look for %s outside of", name)
	}
	b := boundary{known: map[string]bool{}}
	for _, root := range roots {
		if err := b.add(ctx, root); err != nil {
			return OutsideProgram{}, err
		}
	}
	var found OutsideProgram
	var kept []string
	local := false
	for _, dir := range filepath.SplitList(path) {
		if err := ctx.Err(); err != nil {
			return OutsideProgram{}, err
		}
		if !filepath.IsAbs(dir) {
			continue
		}
		if _, err := b.resolve(dir); err != nil {
			local = local || errors.Is(err, ErrRepositoryLocal)
			continue
		}
		if found.Path == "" {
			// With a separator in it the name is checked, not searched for.
			if candidate, err := exec.LookPath(filepath.Join(dir, name)); err == nil {
				program, err := b.resolve(candidate)
				if err != nil {
					local = local || errors.Is(err, ErrRepositoryLocal)
					continue
				}
				if info, err := os.Stat(program); err != nil || !info.Mode().IsRegular() {
					continue
				}
				found.Path = candidate
			}
		}
		if strings.ContainsRune(dir, os.PathListSeparator) {
			dir = `"` + dir + `"` // Windows, where SplitList took the quotes off
		}
		kept = append(kept, dir)
	}
	if found.Path == "" {
		if local {
			return OutsideProgram{}, fmt.Errorf("%s: %w", name, b.local())
		}
		return OutsideProgram{}, fmt.Errorf("%s: %w", name, exec.ErrNotFound)
	}
	found.SearchPath = strings.Join(kept, string(os.PathListSeparator))
	return found, nil
}

// CommandOutside is a command for name, which must not come from the repository
// dir is in (see SearchOutside), run in dir. PATH of env, or of this process if
// env has none, is searched, and the command gets what is left of it. A nil env is
// this process's. What the command starts is in its group.
func CommandOutside(ctx context.Context, name, dir string, env []string, args ...string) (*exec.Cmd, error) {
	if env == nil {
		env = os.Environ()
	}
	path := os.Getenv("PATH")
	for _, entry := range env {
		key, value, _ := strings.Cut(entry, "=")
		if key == "PATH" || runtime.GOOS == "windows" && strings.EqualFold(key, "PATH") {
			path = value
		}
	}
	program, err := SearchOutside(ctx, name, path, dir)
	if err != nil {
		return nil, &exec.Error{Name: name, Err: err}
	}
	cmd := exec.CommandContext(ctx, program.Path, args...)
	cmd.Args[0] = name
	ConfigureGroup(cmd)
	cmd.Dir = dir
	cmd.Env = append(slices.Clone(env), "PATH="+program.SearchPath)
	return cmd, nil
}

// WorktreesUnreadError is the ErrRepositoryLocal for a program that may be in a
// checkout of the repository, whose records do not all say where they are.
type WorktreesUnreadError struct {
	// Record is the first file or folder that could not be read.
	Record string
	Reason error
}

func (e *WorktreesUnreadError) Error() string {
	advice := "restore access to it if that is missing, else mend it with `git worktree repair <path of that worktree>`, run by you in a terminal in the main checkout"
	if errors.Is(e.Reason, errNoCommonDir) {
		advice = "`git worktree repair` does not bring it back; in a record git made it is a file with the one line `../..`, which you can write yourself"
	}
	return fmt.Sprintf("%v, or in a worktree of it that is not known, because %s could not be read (%v): %s; "+
		"`git worktree prune` deletes the record, with what is staged there, so use it only if that worktree is really gone",
		ErrRepositoryLocal, e.Record, e.Reason, advice)
}

// errNoCommonDir is the reason when a worktree's record does not say which
// repository it belongs to.
var errNoCommonDir = errors.New("the file is missing")

// Unwrap leaves Reason out: a record that is missing is no program that is.
func (e *WorktreesUnreadError) Unwrap() error { return ErrRepositoryLocal }

// boundary is what SearchOutside stays outside of.
type boundary struct {
	tops   []os.FileInfo
	common []os.FileInfo
	unread *WorktreesUnreadError // not every checkout of a root's repository is known
	known  map[string]bool
}

func (b *boundary) cannotRead(record string, reason error) {
	if b.unread == nil {
		b.unread = &WorktreesUnreadError{Record: record, Reason: reason}
	}
}

func (b *boundary) add(ctx context.Context, root string) error {
	if root == "" {
		var err error
		if root, err = os.Getwd(); err != nil {
			return err
		}
	}
	start, err := canonicalAbs(root)
	if errors.Is(err, fs.ErrNotExist) {
		return nil // nothing is in it
	}
	if err != nil {
		return err
	}
	dir, err := repositoryTop(start)
	if err != nil {
		return err
	}
	top, err := os.Stat(dir)
	if err != nil {
		return err
	}
	b.tops = append(b.tops, top)
	last := ""
	if _, err := os.Lstat(filepath.Join(dir, ".git")); err == nil {
		last = dir
		if commonDir, common, ok := sharedGitDir(dir); !ok {
			b.cannotRead(whyNoRepository(dir))
		} else if err := b.addRepository(ctx, commonDir, common); err != nil {
			return err
		}
	} else if !errors.Is(err, fs.ErrNotExist) {
		return err
	}
	// The root can be in a git directory: a bare repository, one kept apart from
	// its checkout, or a submodule's in its superproject's.
	gitDir, err := enclosingGitDir(start, last)
	if err != nil || gitDir == "" {
		return err
	}
	info, err := os.Stat(gitDir)
	if err != nil {
		return err
	}
	return b.addRepository(ctx, gitDir, info)
}

func (b *boundary) addRepository(ctx context.Context, commonDir string, common os.FileInfo) error {
	b.common = append(b.common, common)
	b.tops = append(b.tops, common)
	return b.addWorktrees(ctx, filepath.Join(commonDir, "worktrees"))
}

// addWorktrees adds the checkouts the repository has on record. What a
// checkout's own .git says is asked for every folder, but that is a file in it.
func (b *boundary) addWorktrees(ctx context.Context, records string) error {
	entries, err := os.ReadDir(records)
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	if err != nil {
		b.cannotRead(records, err)
		return nil
	}
	var again []string
	for _, entry := range entries {
		if err := ctx.Err(); err != nil {
			return err
		}
		if entry.Type().IsRegular() {
			continue // a record is a folder
		}
		if record := filepath.Join(records, entry.Name()); b.addWorktree(record) != nil {
			again = append(again, record)
		}
	}
	if len(again) == 0 {
		return nil
	}
	// Git adds a record file by file and takes it away the same way.
	if err := waitForRecords(ctx); err != nil {
		return err
	}
	for _, record := range again {
		err := b.addWorktree(record)
		if err == nil {
			continue
		}
		if _, gone := os.Lstat(record); !errors.Is(gone, fs.ErrNotExist) {
			b.cannotRead(filepath.Join(record, "gitdir"), err)
		}
	}
	return nil
}

// addWorktree adds the checkout record names, if there still is one.
func (b *boundary) addWorktree(record string) error {
	named, err := readPointer(filepath.Join(record, "gitdir"))
	if err != nil {
		return err
	}
	if named == "" {
		return errors.New("it names no worktree")
	}
	top, err := os.Stat(filepath.Dir(pointedAt(record, named)))
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	b.tops = append(b.tops, top)
	return nil
}

// waitForRecords is the time git gets to finish a record. Tests replace it.
var waitForRecords = func(ctx context.Context) error {
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-time.After(100 * time.Millisecond):
		return nil
	}
}

// enclosingGitDir is the nearest git directory that dir is or lies in, up to and
// with last, or "".
func enclosingGitDir(dir, last string) (string, error) {
	for current := dir; ; {
		parts := 0
		for _, name := range []string{"HEAD", "objects", "refs"} {
			if _, err := os.Stat(filepath.Join(current, name)); err == nil {
				parts++
			} else if !errors.Is(err, fs.ErrNotExist) {
				return "", err
			}
		}
		if parts == 3 {
			return current, nil
		}
		parent := filepath.Dir(current)
		if current == last || parent == current {
			return "", nil
		}
		current = parent
	}
}

// whyNoRepository is the file that keeps sharedGitDir from an answer for the
// checkout at top, and what is wrong with it.
func whyNoRepository(top string) (string, error) {
	record, _, ok := checkoutGitDirs(top)
	if ok || record == "" {
		return filepath.Join(top, ".git"), errors.New("it does not lead to the repository of this checkout")
	}
	if resolved, err := filepath.EvalSymlinks(record); err == nil {
		record = resolved
	}
	return filepath.Join(record, "commondir"), errNoCommonDir
}

// sharedGitDir is the git directory the checkout at top shares with the other
// checkouts of its repository.
func sharedGitDir(top string) (string, os.FileInfo, bool) {
	_, dir, ok := checkoutGitDirs(top)
	if !ok {
		return "", nil, false
	}
	info, err := os.Stat(dir)
	return dir, info, err == nil && info.IsDir()
}

// inside reports whether dir, a canonical path, is one of the tops or in a
// checkout of the same repository.
func (b *boundary) inside(dir string) (bool, error) {
	if in, ok := b.known[dir]; ok {
		return in, nil
	}
	in, err := b.marks(dir)
	if err != nil {
		return false, err
	}
	if parent := filepath.Dir(dir); !in && parent != dir {
		if in, err = b.inside(parent); err != nil {
			return false, err
		}
	}
	b.known[dir] = in
	return in, nil
}

// refuses reports whether nothing may come from dir, a canonical path: it is
// inside, or it could be and nobody can tell.
func (b *boundary) refuses(dir string) (bool, error) {
	if in, err := b.inside(dir); in || err != nil || b.unread == nil {
		return in, err
	}
	return !outOfReach(dir), nil
}

// outOfReach reports whether the user can change neither path, a canonical one,
// nor any folder it is in.
func outOfReach(path string) bool {
	for {
		if !fixedForUser(path) {
			return false
		}
		parent := filepath.Dir(path)
		if parent == path {
			return true
		}
		path = parent
	}
}

// local is ErrRepositoryLocal, with the reason where nobody could tell.
func (b *boundary) local() error {
	if b.unread != nil {
		return b.unread
	}
	return ErrRepositoryLocal
}

func (b *boundary) marks(dir string) (bool, error) {
	info, err := os.Stat(dir)
	if err != nil {
		return false, err
	}
	for _, top := range b.tops {
		if os.SameFile(info, top) {
			return true, nil
		}
	}
	if _, err := os.Lstat(filepath.Join(dir, ".git")); errors.Is(err, fs.ErrNotExist) {
		return false, nil
	} else if err != nil {
		return false, err
	}
	_, common, ok := sharedGitDir(dir)
	if !ok || b.unread != nil {
		return true, nil
	}
	for _, own := range b.common {
		if os.SameFile(common, own) {
			return true, nil
		}
	}
	return false, nil
}

// resolve returns path without links, or an error when it, or a link on the way
// to it, is inside. Which file a link names is decided where the link is, so one
// in the repository that points out of it is the repository's choice as well, and
// so is a way that leads in and out again: a folder on it can become a link.
func (b *boundary) resolve(path string) (string, error) {
	local := func(at string) error {
		return fmt.Errorf("%s resolves through %s: %w", path, at, b.local())
	}
	current, rest := splitVolume(path)
	for hops := 0; len(rest) > 0; {
		name := rest[0]
		rest = rest[1:]
		switch name {
		case "", ".":
			continue
		case "..":
			// Where that leads is decided by the folder it leaves.
			if refused, err := b.refuses(current); err != nil {
				return "", err
			} else if refused {
				return "", local(current)
			}
			current = filepath.Dir(current)
			continue
		}
		next := filepath.Join(current, name)
		info, err := os.Lstat(next)
		if err != nil {
			return "", err
		}
		// Windows reports a directory junction as irregular.
		if info.Mode()&(os.ModeSymlink|os.ModeIrregular) == 0 {
			current = next
			continue
		}
		if hops++; hops > maxLinkHops {
			return "", fmt.Errorf("%s resolves through more than %d links", path, maxLinkHops)
		}
		if refused, err := b.refuses(current); err != nil {
			return "", err
		} else if refused {
			return "", local(next)
		}
		target, err := os.Readlink(next)
		if err != nil {
			return "", err
		}
		var names []string
		if filepath.IsAbs(target) {
			current, names = splitVolume(target)
		} else {
			names = strings.Split(filepath.ToSlash(target), "/")
		}
		rest = append(names, rest...)
	}
	holder := current
	if info, err := os.Stat(current); err != nil {
		return "", err
	} else if !info.IsDir() {
		holder = filepath.Dir(current)
	}
	if refused, err := b.refuses(holder); err != nil {
		return "", err
	} else if refused || b.unread != nil && !fixedForUser(current) {
		return "", local(current)
	}
	return current, nil
}

// splitVolume is the root an absolute path starts at and the names after it.
func splitVolume(path string) (string, []string) {
	volume := filepath.VolumeName(path)
	return volume + string(filepath.Separator), strings.Split(filepath.ToSlash(path[len(volume):]), "/")
}
