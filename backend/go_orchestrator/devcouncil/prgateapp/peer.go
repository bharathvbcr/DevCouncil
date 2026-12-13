package prgateapp

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os/exec"
	"sort"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// NoticeCodeDuplicatePatchID is the advisory notice code emitted when a pull
	// request's canonical `git patch-id --stable` matches an older open PR.
	NoticeCodeDuplicatePatchID = "duplicate_patch_id"
	// NoticeCodePeerComparisonCapped is the notice code emitted when open peer
	// PRs exceed the configured per-repository cap.
	NoticeCodePeerComparisonCapped = "peer_comparison_capped"
	// NoticeCodeMergeGroupFileCollision is the notice code emitted when a
	// merge_group commit modifies a file also touched by an open peer PR.
	NoticeCodeMergeGroupFileCollision = "merge_group_file_collision"
	// DegradedCodeMergeTreeConflict is the fail-closed code emitted when
	// `git merge-tree --write-tree --no-messages` detects a textual conflict.
	DegradedCodeMergeTreeConflict = "merge_tree_conflict"
	// DegradedCodeMergeTreeError is the fail-closed code emitted when
	// `git merge-tree` cannot complete cleanly.
	DegradedCodeMergeTreeError = "merge_tree_error"

	maxConflictFilesPerPeer = 20
)

// PeerPullRequest carries the bounded metadata for one open peer PR fetched
// on demand from the GitHub REST API.
type PeerPullRequest struct {
	Number       int
	BaseSHA      string
	HeadSHA      string
	ChangedFiles []string
}

// FileCollision records a repository-relative path modified by both the target
// merge_group commit and one or more open peer pull requests.
type FileCollision struct {
	Path        string
	PeerNumbers []int
}

type patchIDResult struct {
	patchID string
	isEmpty bool
}

func hardenedGitArgs(args ...string) []string {
	return append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
	}, args...)
}

// ComputeCanonicalPatchID ports `GitPulse-labs` `compute_canonical_patch_id`:
// runs `git diff --no-ext-diff --no-textconv --binary <base> <head>` and pipes
// the diff bytes into `git patch-id --stable`. Returns `(patchID, isEmpty, err)`.
func ComputeCanonicalPatchID(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) (string, bool, error) {
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		return "", false, errors.New("invalid base or head commit SHA for patch-id")
	}

	diffCmd := exec.CommandContext(ctx, "git", hardenedGitArgs(
		"diff", "--no-ext-diff", "--no-textconv", "--binary", baseSHA, headSHA,
	)...)
	proc.ConfigureGroup(diffCmd)
	diffCmd.WaitDelay = subprocessWaitDelay
	diffCmd.Dir = repoDir
	diffCmd.Env = env
	var diffOut, diffErr bytes.Buffer
	diffCmd.Stdout = &diffOut
	diffCmd.Stderr = &diffErr
	err, timedOut := proc.RunBounded(ctx, diffCmd.Run)
	if timedOut {
		return "", false, errors.New("git diff did not finish within deadline")
	}
	if err != nil {
		return "", false, fmt.Errorf("git diff failed: %w", err)
	}
	if diffOut.Len() == 0 {
		return "empty", true, nil
	}

	pidCmd := exec.CommandContext(ctx, "git", hardenedGitArgs("patch-id", "--stable")...)
	proc.ConfigureGroup(pidCmd)
	pidCmd.WaitDelay = subprocessWaitDelay
	pidCmd.Dir = repoDir
	pidCmd.Env = env
	pidCmd.Stdin = bytes.NewReader(diffOut.Bytes())
	var pidOut, pidErr bytes.Buffer
	pidCmd.Stdout = &pidOut
	pidCmd.Stderr = &pidErr
	err, timedOut = proc.RunBounded(ctx, pidCmd.Run)
	if timedOut {
		return "", false, errors.New("git patch-id --stable did not finish within deadline")
	}
	if err != nil {
		return "", false, fmt.Errorf("git patch-id --stable failed: %w", err)
	}

	fields := strings.Fields(pidOut.String())
	if len(fields) == 0 || strings.TrimSpace(fields[0]) == "" {
		return "empty", true, nil
	}
	return strings.TrimSpace(fields[0]), false, nil
}

// SimulateMergeConflicts runs strictly local `git merge-tree --write-tree
// --no-messages` (with `--merge-base <baseSHA>` when provided, so shallow
// fetches without full history still compute a 3-way merge) to detect textual
// conflicts without touching the working tree or index.
func SimulateMergeConflicts(ctx context.Context, repoDir string, env []string, baseSHA, headSHA, peerHeadSHA string) (bool, []string, error) {
	if !gitrev.IsSHA40(headSHA) || !gitrev.IsSHA40(peerHeadSHA) {
		return false, nil, errors.New("invalid commit SHA for merge-tree")
	}

	args := []string{"merge-tree", "--write-tree", "--no-messages"}
	if gitrev.IsSHA40(baseSHA) {
		args = append(args, "--merge-base", baseSHA)
	}
	args = append(args, headSHA, peerHeadSHA)

	cmd := exec.CommandContext(ctx, "git", hardenedGitArgs(args...)...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = repoDir
	cmd.Env = env
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return false, nil, errors.New("git merge-tree did not finish within deadline")
	}
	if err == nil {
		return false, nil, nil
	}

	var exitErr *exec.ExitError
	if !errors.As(err, &exitErr) || exitErr.ExitCode() != 1 {
		return false, nil, fmt.Errorf("git merge-tree failed: %w", err)
	}

	// Exit status 1 indicates conflicts; parse conflicted file paths from stdout
	// (skipping line 0 which holds the resulting tree OID).
	lines := strings.Split(stdout.String(), "\n")
	seen := make(map[string]struct{})
	var files []string
	for i := 1; i < len(lines); i++ {
		_, path, ok := strings.Cut(lines[i], "\t")
		if !ok {
			continue
		}
		trimmed := strings.TrimSpace(path)
		if trimmed == "" {
			continue
		}
		if gitrev.CheckRepoPath(trimmed) != nil {
			continue
		}
		if _, dup := seen[trimmed]; !dup {
			seen[trimmed] = struct{}{}
			files = append(files, trimmed)
		}
	}
	sort.Strings(files)
	return true, files, nil
}

// ChangedFilesFromBlast extracts sorted, validated repository-relative paths
// from a `devmap.Blast` result.
func ChangedFilesFromBlast(b *devmap.Blast) []string {
	if b == nil || len(b.ChangedFiles) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(b.ChangedFiles))
	out := make([]string, 0, len(b.ChangedFiles))
	for _, f := range b.ChangedFiles {
		p := strings.TrimSpace(f.Path)
		if p == "" || gitrev.CheckRepoPath(p) != nil {
			continue
		}
		if _, dup := seen[p]; !dup {
			seen[p] = struct{}{}
			out = append(out, p)
		}
	}
	sort.Strings(out)
	return out
}

// DiffChangedFiles computes sorted, validated repository-relative paths changed
// between `baseSHA` and `headSHA`.
func DiffChangedFiles(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) ([]string, error) {
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		return nil, errors.New("invalid commit SHA for diff changed files")
	}
	cmd := exec.CommandContext(ctx, "git", hardenedGitArgs(
		"diff", "--name-only", "--no-ext-diff", "--no-textconv", baseSHA, headSHA,
	)...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = repoDir
	cmd.Env = env
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return nil, errors.New("git diff --name-only did not finish within deadline")
	}
	if err != nil {
		return nil, fmt.Errorf("git diff --name-only failed: %w", err)
	}
	seen := make(map[string]struct{})
	var out []string
	for _, line := range strings.Split(stdout.String(), "\n") {
		p := strings.TrimSpace(line)
		if p == "" || gitrev.CheckRepoPath(p) != nil {
			continue
		}
		if _, dup := seen[p]; !dup {
			seen[p] = struct{}{}
			out = append(out, p)
		}
	}
	sort.Strings(out)
	return out, nil
}

// DetectFileCollisions compares target changed file paths against peer pull
// request file lists returned by the GitHub API and returns deterministic
// file-level collisions sorted by path and peer PR number.
func DetectFileCollisions(changedFiles []string, peers []PeerPullRequest) []FileCollision {
	if len(changedFiles) == 0 || len(peers) == 0 {
		return nil
	}
	targetSet := make(map[string]struct{}, len(changedFiles))
	for _, p := range changedFiles {
		if p != "" && gitrev.CheckRepoPath(p) == nil {
			targetSet[p] = struct{}{}
		}
	}
	if len(targetSet) == 0 {
		return nil
	}

	byPath := make(map[string]map[int]struct{})
	for _, peer := range peers {
		if peer.Number <= 0 {
			continue
		}
		for _, pf := range peer.ChangedFiles {
			if _, hit := targetSet[pf]; hit {
				if byPath[pf] == nil {
					byPath[pf] = make(map[int]struct{})
				}
				byPath[pf][peer.Number] = struct{}{}
			}
		}
	}
	if len(byPath) == 0 {
		return nil
	}

	paths := make([]string, 0, len(byPath))
	for p := range byPath {
		paths = append(paths, p)
	}
	sort.Strings(paths)

	out := make([]FileCollision, 0, len(paths))
	for _, p := range paths {
		nums := make([]int, 0, len(byPath[p]))
		for n := range byPath[p] {
			nums = append(nums, n)
		}
		sort.Ints(nums)
		out = append(out, FileCollision{Path: p, PeerNumbers: nums})
	}
	return out
}

// FindOlderDuplicatePatchID finds the oldest open peer pull request
// (`peerNumber < targetPR`) whose non-empty canonical patch-id matches
// `targetPatchID`.
func FindOlderDuplicatePatchID(targetPR int, targetPatchID string, targetEmpty bool, peerPatchIDs map[int]patchIDResult) (int, bool) {
	if targetEmpty || targetPatchID == "" || targetPatchID == "empty" || targetPR <= 0 {
		return 0, false
	}
	canonical := 0
	for peerNum, res := range peerPatchIDs {
		if peerNum <= 0 || peerNum >= targetPR {
			continue
		}
		if res.isEmpty || res.patchID != targetPatchID {
			continue
		}
		if canonical == 0 || peerNum < canonical {
			canonical = peerNum
		}
	}
	if canonical == 0 {
		return 0, false
	}
	return canonical, true
}

func appendBoundedComparisonNotice(report *prgate.Report, evaluatedCount, maxPeers int) {
	if report == nil {
		return
	}
	for _, existing := range report.Notices {
		if existing.Code == NoticeCodePeerComparisonCapped {
			return
		}
	}
	if maxPeers <= 0 {
		maxPeers = DefaultMaxPeerPRs
	}
	report.Notices = append(report.Notices, prgate.NoticeItem{
		Code: NoticeCodePeerComparisonCapped,
		Message: fmt.Sprintf("Evaluated first %d open pull request(s) (per-repository cap %d); additional open pull requests were not compared.",
			evaluatedCount, maxPeers),
	})
	report.Summary.Notices = len(report.Notices)
}

func evaluatePeersInRepo(ctx context.Context, repoDir string, env []string, devMapBin string, req RunRequest, report *prgate.Report) {
	if report == nil {
		return
	}
	if req.PeersTruncated {
		appendBoundedComparisonNotice(report, len(req.Peers), req.MaxPeers)
	}
	if len(req.Peers) == 0 {
		return
	}

	peers := append([]PeerPullRequest(nil), req.Peers...)
	sort.Slice(peers, func(i, j int) bool { return peers[i].Number < peers[j].Number })

	switch req.EventType {
	case "", "pull_request":
		evaluatePullRequestDedup(ctx, repoDir, env, req, peers, report)
	case "merge_group":
		evaluateMergeGroupPeers(ctx, repoDir, env, devMapBin, req, peers, report)
	}

	report.Summary.Notices = len(report.Notices)
	report.Summary.Degraded = len(report.Degraded)
}

func evaluatePullRequestDedup(ctx context.Context, repoDir string, env []string, req RunRequest, peers []PeerPullRequest, report *prgate.Report) {
	targetPatchID, targetEmpty, err := ComputeCanonicalPatchID(ctx, repoDir, env, req.BaseSHA, req.HeadSHA)
	if err != nil || targetEmpty {
		return
	}

	peerPatchIDs := make(map[int]patchIDResult, len(peers))
	for _, peer := range peers {
		if peer.Number <= 0 || peer.Number == req.PullNumber || !gitrev.IsSHA40(peer.HeadSHA) {
			continue
		}
		peerBase := peer.BaseSHA
		if !gitrev.IsSHA40(peerBase) {
			peerBase = req.BaseSHA
		}
		pid, isEmpty, pidErr := ComputeCanonicalPatchID(ctx, repoDir, env, peerBase, peer.HeadSHA)
		if pidErr != nil {
			continue
		}
		peerPatchIDs[peer.Number] = patchIDResult{patchID: pid, isEmpty: isEmpty}
	}

	if canonicalPR, dup := FindOlderDuplicatePatchID(req.PullNumber, targetPatchID, targetEmpty, peerPatchIDs); dup {
		shortID := targetPatchID
		if len(shortID) > 12 {
			shortID = shortID[:12]
		}
		report.Notices = append(report.Notices, prgate.NoticeItem{
			Code: NoticeCodeDuplicatePatchID,
			Message: fmt.Sprintf("Advisory: canonical patch-id %s matches older open pull request #%d (no pull requests were closed).",
				shortID, canonicalPR),
		})
	}
}

func evaluateMergeGroupPeers(ctx context.Context, repoDir string, env []string, devMapBin string, req RunRequest, peers []PeerPullRequest, report *prgate.Report) {
	nonSelfPeers := make([]PeerPullRequest, 0, len(peers))
	for _, peer := range peers {
		if peer.HeadSHA == req.HeadSHA {
			continue
		}
		nonSelfPeers = append(nonSelfPeers, peer)
	}

	addedDegraded := false
	for _, peer := range nonSelfPeers {
		if !gitrev.IsSHA40(peer.HeadSHA) {
			continue
		}
		hasConflict, conflictFiles, err := SimulateMergeConflicts(ctx, repoDir, env, req.BaseSHA, req.HeadSHA, peer.HeadSHA)
		if err != nil {
			report.Degraded = append(report.Degraded, prgate.DegradedItem{
				Code:    DegradedCodeMergeTreeError,
				Message: fmt.Sprintf("Merge-tree conflict check against open pull request #%d failed to complete; failing closed.", peer.Number),
			})
			addedDegraded = true
			continue
		}
		if hasConflict {
			addedDegraded = true
			if len(conflictFiles) == 0 {
				report.Degraded = append(report.Degraded, prgate.DegradedItem{
					Code:    DegradedCodeMergeTreeConflict,
					Message: fmt.Sprintf("Textual merge conflict detected against open pull request #%d.", peer.Number),
				})
				continue
			}
			limit := len(conflictFiles)
			if limit > maxConflictFilesPerPeer {
				limit = maxConflictFilesPerPeer
			}
			for i := 0; i < limit; i++ {
				report.Degraded = append(report.Degraded, prgate.DegradedItem{
					Code:    DegradedCodeMergeTreeConflict,
					Path:    conflictFiles[i],
					Message: fmt.Sprintf("Textual merge conflict detected against open pull request #%d.", peer.Number),
				})
			}
		}
	}

	var changedFiles []string
	if strings.TrimSpace(devMapBin) != "" {
		if blast, err := devmap.New(devMapBin, repoDir).Blast(ctx, req.BaseSHA); err == nil && blast != nil {
			changedFiles = ChangedFilesFromBlast(blast)
		}
	}
	if len(changedFiles) == 0 {
		if diffFiles, err := DiffChangedFiles(ctx, repoDir, env, req.BaseSHA, req.HeadSHA); err == nil {
			changedFiles = diffFiles
		}
	}

	collisions := DetectFileCollisions(changedFiles, nonSelfPeers)
	for _, col := range collisions {
		report.Notices = append(report.Notices, prgate.NoticeItem{
			Code:    NoticeCodeMergeGroupFileCollision,
			Path:    col.Path,
			Message: fmt.Sprintf("Changed file overlaps with open pull request(s) %s.", formatPRNumberList(col.PeerNumbers)),
		})
	}

	if addedDegraded && report.Outcome == prgate.OutcomeSuccess {
		report.Outcome = prgate.OutcomeFailure
	}
}

func formatPRNumberList(nums []int) string {
	parts := make([]string, 0, len(nums))
	for _, n := range nums {
		parts = append(parts, "#"+strconv.Itoa(n))
	}
	return strings.Join(parts, ", ")
}
