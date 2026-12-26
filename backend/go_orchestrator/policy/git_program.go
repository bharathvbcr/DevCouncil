package policy

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// foundGitsAge is how long the answer to which git to ask is used again. A line
// can hold thousands of commands that ask, and a host stays up for days.
const foundGitsAge = 10 * time.Second

type foundGit struct {
	program proc.OutsideProgram
	at      time.Time
}

var (
	foundGitsMu sync.Mutex
	foundGits   = map[string]foundGit{} // by the working folder, PATH and the roots
)

// findGit is the git the gate asks about roots: the first on PATH that lies
// outside of them and of every other checkout of the same repository. What is
// in a checkout is what the gate judges, so it has no say in the answer. The
// search ends with ctx.
func findGit(ctx context.Context, roots ...string) (proc.OutsideProgram, error) {
	dir, err := os.Getwd()
	if err != nil {
		return searchGit(ctx, roots...)
	}
	key := strings.Join(append([]string{dir, os.Getenv("PATH")}, roots...), "\x00")
	foundGitsMu.Lock()
	known, ok := foundGits[key]
	foundGitsMu.Unlock()
	if ok && time.Since(known.at) < foundGitsAge {
		return known.program, nil
	}
	git, err := searchGit(ctx, roots...)
	if err != nil {
		return proc.OutsideProgram{}, err
	}
	foundGitsMu.Lock()
	defer foundGitsMu.Unlock()
	if len(foundGits) >= 64 {
		clear(foundGits)
	}
	foundGits[key] = foundGit{program: git, at: time.Now()}
	return git, nil
}

func searchGit(ctx context.Context, roots ...string) (proc.OutsideProgram, error) {
	// A folder on PATH may be on a disk that does not answer.
	answer := make(chan proc.OutsideProgram, 1)
	err, timedOut := proc.RunBounded(ctx, func() error {
		git, err := proc.SearchOutside(ctx, "git", os.Getenv("PATH"), roots...)
		answer <- git
		return err
	})
	if timedOut {
		return proc.OutsideProgram{}, ctx.Err()
	}
	if err != nil {
		return proc.OutsideProgram{}, err
	}
	return <-answer, nil
}

// inFull is dir from the top of its file system, for a command that starts
// elsewhere. It is not tidied: what ".." leads to after a link is not in the text.
func inFull(dir string) (string, error) {
	if filepath.IsAbs(dir) {
		return dir, nil
	}
	if filepath.VolumeName(dir) != "" || dir != "" && os.IsPathSeparator(dir[0]) {
		return filepath.Abs(dir) // Windows: from a drive's own folder
	}
	working, err := os.Getwd()
	if err != nil {
		return "", err
	}
	return working + string(filepath.Separator) + dir, nil
}

// changeInto is the folder `git -C value` works in when it starts in dir. ok is
// false when ".." leads elsewhere than the text says, or that cannot be told, so
// that nobody judges another folder than the one git uses.
func changeInto(dir, value string) (into string, ok bool) {
	into = filepath.FromSlash(value)
	if !filepath.IsAbs(into) {
		into = dir + string(filepath.Separator) + into
	}
	_, asWritten, there := withoutDots(into)
	return filepath.Clean(into), there && asWritten
}

// gitCommand is a command for git. env is its environment, in which PATH is
// replaced. It starts at the top of git's file system, as a wrapper called git may
// go by the files where it starts, so args name folders in full.
func gitCommand(ctx context.Context, git proc.OutsideProgram, env []string, args ...string) *exec.Cmd {
	cmd := exec.CommandContext(ctx, git.Path, args...)
	cmd.Args[0] = "git" // as a search on PATH would
	proc.ConfigureGroup(cmd)
	cmd.Dir = filepath.VolumeName(git.Path) + string(filepath.Separator)
	cmd.Env = append(env, "PATH="+git.SearchPath, "PWD="+cmd.Dir)
	return cmd
}
