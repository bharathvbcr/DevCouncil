package gitrev

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os/exec"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const mergeTreeWaitDelay = 2 * time.Second

// MergeTreeCheck runs a quarantined 3-way
// `git merge-tree --write-tree --name-only --merge-base=<base> <headA> <headB>`
// without mutating the repository index or working tree.
//
// Exit 0 means a clean merge; exit 1 means a 3-way textual conflict (with
// validated, sorted conflicted repository paths returned). Any other exit code
// or timeout returns an error.
func MergeTreeCheck(
	ctx context.Context,
	repoDir string,
	env []string,
	baseSHA, headA, headB string,
) (bool, []string, error) {
	if !IsRefToken(baseSHA) {
		return false, nil, fmt.Errorf("invalid merge-tree base revision %q", baseSHA)
	}
	if !IsRefToken(headA) {
		return false, nil, fmt.Errorf("invalid merge-tree headA revision %q", headA)
	}
	if !IsRefToken(headB) {
		return false, nil, fmt.Errorf("invalid merge-tree headB revision %q", headB)
	}

	hardened := []string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
		"-c", "core.quotePath=false",
		"merge-tree", "--write-tree", "--name-only",
		"--merge-base=" + baseSHA,
		headA, headB,
	}
	if len(env) == 0 {
		env = nil
	}
	cmd, err := proc.CommandOutside(ctx, "git", repoDir, env, hardened...)
	if err != nil {
		return false, nil, fmt.Errorf("git merge-tree failed: %w", err)
	}
	cmd.WaitDelay = mergeTreeWaitDelay
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr

	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return false, nil, errors.New("git merge-tree timed out")
	}
	if err == nil {
		return false, nil, nil
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) && exitErr.ExitCode() == 1 {
		paths := ParseMergeTreeConflictPaths(stdout.String())
		return true, paths, nil
	}
	return false, nil, fmt.Errorf("git merge-tree failed: %w", err)
}

// ParseMergeTreeConflictPaths extracts sorted, validated repository paths from
// the stdout of `git merge-tree --write-tree --name-only`.
func ParseMergeTreeConflictPaths(stdout string) []string {
	lines := strings.Split(strings.ReplaceAll(stdout, "\r\n", "\n"), "\n")
	if len(lines) <= 1 {
		return nil
	}
	seen := make(map[string]struct{})
	var paths []string
	// Line 0 is the resulting tree OID; subsequent lines until the first blank
	// line are the conflicted repository paths emitted by `--name-only`.
	for _, line := range lines[1:] {
		if strings.TrimSpace(line) == "" {
			break
		}
		if CheckRepoPath(line) != nil {
			continue
		}
		if _, dup := seen[line]; !dup {
			seen[line] = struct{}{}
			paths = append(paths, line)
		}
	}
	sort.Strings(paths)
	return paths
}
