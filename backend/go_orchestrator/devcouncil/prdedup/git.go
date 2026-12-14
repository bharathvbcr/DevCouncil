// Package prdedup provides pure-Go canonical `git patch-id --stable`
// fingerprinting, `git merge-tree --write-tree --no-messages` conflict
// simulation, privacy-safe DevMap symbol hashing, and a bounded repo-scoped
// PRIndex for O(1) duplicate and cross-PR semantic symbol-overlap detection.
package prdedup

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os/exec"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// subprocessWaitDelay bounds how long a child's output pipes may remain open
	// after context cancellation kills its process group.
	subprocessWaitDelay = 5 * time.Second
	// maxDiffBytes caps the raw `git diff` payload piped into `git patch-id`.
	maxDiffBytes = 32 << 20 // 32 MiB
	// maxPlumbingOutputBytes caps stdout/stderr for git patch-id and merge-tree.
	maxPlumbingOutputBytes = 2 << 20 // 2 MiB
)

// PatchIDResult holds the canonical `git patch-id --stable` fingerprint for a diff.
type PatchIDResult struct {
	PatchID string `json:"patch_id"`
	Empty   bool   `json:"empty"`
}

// MergeTreeResult holds the outcome of `git merge-tree --write-tree --no-messages`.
type MergeTreeResult struct {
	HasConflicts  bool     `json:"has_conflicts"`
	TreeOID       string   `json:"tree_oid,omitempty"`
	ConflictFiles []string `json:"conflict_files,omitempty"`
}

func validateGitRefArg(name, ref string) (string, error) {
	ref = strings.TrimSpace(ref)
	if ref == "" {
		return "", fmt.Errorf("%s ref is empty", name)
	}
	if strings.HasPrefix(ref, "-") || strings.ContainsAny(ref, "\x00\r\n") {
		return "", fmt.Errorf("invalid %s ref %q", name, ref)
	}
	return ref, nil
}

func hardenedGitArgs(args ...string) []string {
	return append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
	}, args...)
}

// ComputeCanonicalPatchID computes canonical `git patch-id --stable` over
// `git diff --no-ext-diff --no-textconv --binary <base> <head>`, matching
// `GitPulse-labs/src-tauri/src/github/orchestrate.rs::compute_canonical_patch_id`.
// An empty diff returns PatchIDResult{PatchID: "empty", Empty: true}.
func ComputeCanonicalPatchID(ctx context.Context, repoDir, base, head string) (PatchIDResult, error) {
	if strings.TrimSpace(repoDir) == "" {
		return PatchIDResult{}, errors.New("repository directory is empty")
	}
	baseRef, err := validateGitRefArg("base", base)
	if err != nil {
		return PatchIDResult{}, err
	}
	headRef, err := validateGitRefArg("head", head)
	if err != nil {
		return PatchIDResult{}, err
	}

	diffArgs := hardenedGitArgs("diff", "--no-ext-diff", "--no-textconv", "--binary", baseRef, headRef)
	diffStdout := &proc.CappedBuffer{Limit: maxDiffBytes}
	diffStderr := &proc.CappedBuffer{Limit: maxPlumbingOutputBytes}
	diffErr, diffTimedOut := runGitCommand(ctx, repoDir, nil, diffStdout, diffStderr, diffArgs...)
	if diffTimedOut {
		return PatchIDResult{}, errors.New("git diff timed out")
	}
	if diffErr != nil {
		return PatchIDResult{}, fmt.Errorf("git diff failed: %w", diffErr)
	}
	if diffStdout.Overflowed() {
		return PatchIDResult{}, fmt.Errorf("git diff exceeded %d byte cap", maxDiffBytes)
	}

	diffBytes := diffStdout.Bytes()
	if len(diffBytes) == 0 {
		return PatchIDResult{PatchID: "empty", Empty: true}, nil
	}

	patchArgs := hardenedGitArgs("patch-id", "--stable")
	patchStdout := &proc.CappedBuffer{Limit: maxPlumbingOutputBytes}
	patchStderr := &proc.CappedBuffer{Limit: maxPlumbingOutputBytes}
	patchErr, patchTimedOut := runGitCommand(ctx, repoDir, diffBytes, patchStdout, patchStderr, patchArgs...)
	if patchTimedOut {
		return PatchIDResult{}, errors.New("git patch-id --stable timed out")
	}
	if patchErr != nil {
		return PatchIDResult{}, fmt.Errorf("git patch-id --stable failed: %w", patchErr)
	}

	fields := strings.Fields(patchStdout.String())
	if len(fields) == 0 || strings.TrimSpace(fields[0]) == "" {
		return PatchIDResult{PatchID: "empty", Empty: true}, nil
	}
	return PatchIDResult{
		PatchID: strings.TrimSpace(fields[0]),
		Empty:   false,
	}, nil
}

// SimulateMergeConflicts runs strictly local `git merge-tree --write-tree --no-messages <base> <head>`
// to detect textual merge conflicts without touching the working tree or index.
//
// Fail-closed: exit status 0 returns HasConflicts=false; exit status 1 returns
// HasConflicts=true with sorted, validated ConflictFiles; any other execution
// error, timeout, or output overflow returns an error.
func SimulateMergeConflicts(ctx context.Context, repoDir, base, head string) (MergeTreeResult, error) {
	if strings.TrimSpace(repoDir) == "" {
		return MergeTreeResult{}, errors.New("repository directory is empty")
	}
	baseRef, err := validateGitRefArg("base", base)
	if err != nil {
		return MergeTreeResult{}, err
	}
	headRef, err := validateGitRefArg("head", head)
	if err != nil {
		return MergeTreeResult{}, err
	}

	args := hardenedGitArgs("merge-tree", "--write-tree", "--no-messages", baseRef, headRef)
	stdout := &proc.CappedBuffer{Limit: maxPlumbingOutputBytes}
	stderr := &proc.CappedBuffer{Limit: maxPlumbingOutputBytes}
	runErr, timedOut := runGitCommand(ctx, repoDir, nil, stdout, stderr, args...)
	if timedOut {
		return MergeTreeResult{}, errors.New("git merge-tree timed out")
	}
	if stdout.Overflowed() {
		return MergeTreeResult{}, fmt.Errorf("git merge-tree output exceeded %d byte cap", maxPlumbingOutputBytes)
	}

	outStr := stdout.String()
	lines := strings.Split(strings.TrimRight(outStr, "\r\n"), "\n")
	treeOID := ""
	if len(lines) > 0 {
		treeOID = strings.TrimSpace(lines[0])
	}

	if runErr == nil {
		return MergeTreeResult{
			HasConflicts: false,
			TreeOID:      treeOID,
		}, nil
	}

	var exitErr *exec.ExitError
	if !errors.As(runErr, &exitErr) || exitErr.ExitCode() != 1 {
		return MergeTreeResult{}, fmt.Errorf("git merge-tree failed: %w", runErr)
	}
	if !gitrev.IsFullSHA(treeOID) {
		return MergeTreeResult{}, fmt.Errorf("git merge-tree failed without producing a tree OID: %w", runErr)
	}

	// Exit status 1 indicates merge conflicts; parse conflicted paths from lines after line 0.
	seen := make(map[string]struct{})
	for _, line := range lines[1:] {
		if _, path, ok := strings.Cut(line, "\t"); ok {
			trimmed := strings.TrimSpace(path)
			if trimmed == "" {
				continue
			}
			if err := gitrev.CheckRepoPath(trimmed); err != nil {
				continue
			}
			seen[trimmed] = struct{}{}
		}
	}
	files := make([]string, 0, len(seen))
	for p := range seen {
		files = append(files, p)
	}
	sort.Strings(files)

	return MergeTreeResult{
		HasConflicts:  true,
		TreeOID:       treeOID,
		ConflictFiles: files,
	}, nil
}

func runGitCommand(ctx context.Context, repoDir string, stdinBytes []byte, stdout, stderr *proc.CappedBuffer, args ...string) (error, bool) {
	cmd := exec.CommandContext(ctx, "git", args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = repoDir
	if len(stdinBytes) > 0 {
		cmd.Stdin = bytes.NewReader(stdinBytes)
	}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	return proc.RunBounded(ctx, cmd.Run)
}
