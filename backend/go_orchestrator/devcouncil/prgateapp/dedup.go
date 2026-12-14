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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// MaxSiblingPRs bounds how many open sibling PRs on the same base branch
	// are inspected per webhook delivery to stay within GitHub API rate limits
	// and DefaultJobTimeout.
	MaxSiblingPRs = 50
	// MaxSiblingFetches bounds how many overlapping sibling head SHAs are
	// fetched into the ephemeral CLIRunner repository per job.
	MaxSiblingFetches = 10
	// MaxPRFilesPerPR bounds changed files fetched per PR via the GitHub API.
	MaxPRFilesPerPR = 100
)

// SiblingPR identifies an open sibling pull request on the same base branch
// selected for local `git patch-id --stable` and `git merge-tree` inspection.
type SiblingPR struct {
	Number           int      `json:"number"`
	HeadSHA          string   `json:"head_sha"`
	BaseSHA          string   `json:"base_sha,omitempty"`
	OverlappingPaths []string `json:"overlapping_paths,omitempty"`
}

// SiblingOverlap records the deduplication and 3-way merge collision findings
// for one sibling pull request relative to the target PR or merge_group.
type SiblingOverlap struct {
	Number           int      `json:"number"`
	HeadSHA          string   `json:"head_sha"`
	DuplicatePatch   bool     `json:"duplicate_patch"`
	PatchID          string   `json:"patch_id,omitempty"`
	OverlappingPaths []string `json:"overlapping_paths,omitempty"`
	HasConflict      bool     `json:"has_conflict"`
	ConflictPaths    []string `json:"conflict_paths,omitempty"`
}

// DedupReport summarizes pre-CI deduplication and merge collision checks.
type DedupReport struct {
	BaseRef           string           `json:"base_ref,omitempty"`
	BaseSHA           string           `json:"base_sha"`
	HeadSHA           string           `json:"head_sha"`
	TargetPatchID     string           `json:"target_patch_id,omitempty"`
	InspectedSiblings int              `json:"inspected_siblings"`
	FetchedSiblings   int              `json:"fetched_siblings"`
	Overlaps          []SiblingOverlap `json:"overlaps,omitempty"`
	Degraded          []string         `json:"degraded,omitempty"`
}

// HasBlockingCollision reports whether the dedup report detected a duplicate
// patch or a 3-way merge conflict with any open sibling pull request.
func (r DedupReport) HasBlockingCollision() bool {
	for _, ov := range r.Overlaps {
		if ov.DuplicatePatch || ov.HasConflict {
			return true
		}
	}
	return false
}

// runLocalDedup computes canonical `git patch-id --stable` duplicates and
// quarantined `git merge-tree --write-tree --name-only` 3-way merge conflicts
// strictly AFTER installation credentials have been purged from the workdir.
func runLocalDedup(
	ctx context.Context,
	repoDir string,
	noAuthGitEnv []string,
	baseSHA, headSHA, baseRef string,
	fetchedSiblings []SiblingPR,
	inspectedCount int,
	initialDegraded []string,
) DedupReport {
	report := DedupReport{
		BaseRef:           baseRef,
		BaseSHA:           baseSHA,
		HeadSHA:           headSHA,
		InspectedSiblings: inspectedCount,
		FetchedSiblings:   len(fetchedSiblings),
	}
	for _, code := range initialDegraded {
		report.Degraded = appendUnique(report.Degraded, code)
	}

	if len(fetchedSiblings) == 0 {
		sort.Strings(report.Degraded)
		return report
	}

	targetBase := baseSHA
	if mb, err := gitMergeBase(ctx, repoDir, noAuthGitEnv, baseSHA, headSHA); err == nil {
		targetBase = mb
	}

	targetPatchID, err := computeGitPatchID(ctx, repoDir, noAuthGitEnv, targetBase, headSHA)
	if err != nil {
		report.Degraded = appendUnique(report.Degraded, "target_patch_id_failed")
	} else {
		report.TargetPatchID = targetPatchID
	}

	targetFiles, err := gitDiffChangedPaths(ctx, repoDir, noAuthGitEnv, targetBase, headSHA)
	if err != nil {
		report.Degraded = appendUnique(report.Degraded, "target_diff_paths_failed")
	}
	targetFileSet := make(map[string]struct{}, len(targetFiles))
	for _, p := range targetFiles {
		targetFileSet[p] = struct{}{}
	}

	// Deterministic order by PR number ascending.
	sorted := make([]SiblingPR, len(fetchedSiblings))
	copy(sorted, fetchedSiblings)
	sort.Slice(sorted, func(i, j int) bool {
		return sorted[i].Number < sorted[j].Number
	})

	for _, sib := range sorted {
		ov := SiblingOverlap{
			Number:  sib.Number,
			HeadSHA: sib.HeadSHA,
		}

		// Resolve this sibling's own merge-base from sib.BaseSHA (or target
		// baseSHA fallback when BaseSHA is absent) and sib.HeadSHA so stale
		// branches are never diffed against unrelated commits on main.
		sibBaseInput := baseSHA
		if gitrev.IsSHA40(sib.BaseSHA) {
			sibBaseInput = sib.BaseSHA
		}
		sibBase, sibBaseErr := gitMergeBase(ctx, repoDir, noAuthGitEnv, sibBaseInput, sib.HeadSHA)
		if sibBaseErr != nil {
			report.Degraded = appendUnique(report.Degraded, fmt.Sprintf("sibling_merge_base_failed_pr_%d", sib.Number))
			continue
		}

		// Merge API-detected overlapping paths with local git diff overlap.
		overlapSet := make(map[string]struct{}, len(sib.OverlappingPaths))
		for _, p := range sib.OverlappingPaths {
			if gitrev.CheckRepoPath(p) == nil {
				overlapSet[p] = struct{}{}
			}
		}
		if sibFiles, err := gitDiffChangedPaths(ctx, repoDir, noAuthGitEnv, sibBase, sib.HeadSHA); err == nil {
			for _, p := range sibFiles {
				if _, ok := targetFileSet[p]; ok && gitrev.CheckRepoPath(p) == nil {
					overlapSet[p] = struct{}{}
				}
			}
		}
		if len(overlapSet) > 0 {
			ov.OverlappingPaths = make([]string, 0, len(overlapSet))
			for p := range overlapSet {
				ov.OverlappingPaths = append(ov.OverlappingPaths, p)
			}
			sort.Strings(ov.OverlappingPaths)
		}

		// Compute canonical patch-id for the sibling relative to its own sibBase.
		sibPatchID, patchErr := computeGitPatchID(ctx, repoDir, noAuthGitEnv, sibBase, sib.HeadSHA)
		if patchErr != nil {
			report.Degraded = appendUnique(report.Degraded, fmt.Sprintf("sibling_patch_id_failed_pr_%d", sib.Number))
		} else {
			ov.PatchID = sibPatchID
			if targetPatchID != "" && sibPatchID != "" && targetPatchID == sibPatchID {
				ov.DuplicatePatch = true
			}
		}

		// Quarantined 3-way merge-tree check using the true common merge-base
		// between headSHA and sib.HeadSHA (no index or working tree mutation).
		commonBase, commonErr := gitMergeBase(ctx, repoDir, noAuthGitEnv, headSHA, sib.HeadSHA)
		if commonErr != nil {
			report.Degraded = appendUnique(report.Degraded, fmt.Sprintf("sibling_merge_base_failed_pr_%d", sib.Number))
		} else {
			hasConflict, conflictPaths, mergeErr := gitMergeTreeCheck(ctx, repoDir, noAuthGitEnv, commonBase, headSHA, sib.HeadSHA)
			if mergeErr != nil {
				report.Degraded = appendUnique(report.Degraded, fmt.Sprintf("merge_tree_failed_pr_%d", sib.Number))
			} else if hasConflict {
				ov.HasConflict = true
				ov.ConflictPaths = conflictPaths
			}
		}

		if ov.DuplicatePatch || ov.HasConflict || len(ov.OverlappingPaths) > 0 {
			report.Overlaps = append(report.Overlaps, ov)
		}
	}

	sort.Strings(report.Degraded)
	return report
}

func appendUnique(items []string, item string) []string {
	for _, existing := range items {
		if existing == item {
			return items
		}
	}
	return append(items, item)
}

func gitMergeBase(ctx context.Context, repoDir string, env []string, revA, revB string) (string, error) {
	out, err := runHardenedGitBytes(ctx, repoDir, env, nil, "merge-base", revA, revB)
	if err != nil {
		return "", err
	}
	mb := strings.TrimSpace(string(out))
	if !gitrev.IsSHA40(mb) {
		return "", fmt.Errorf("git merge-base returned invalid commit SHA %q", mb)
	}
	return mb, nil
}

// gitIsAncestor reports whether maybeAncestor is an ancestor of descendant.
func gitIsAncestor(ctx context.Context, repoDir string, env []string, maybeAncestor, descendant string) bool {
	if !gitrev.IsSHA40(maybeAncestor) || !gitrev.IsSHA40(descendant) {
		return false
	}
	_, err := runHardenedGitBytes(ctx, repoDir, env, nil, "merge-base", "--is-ancestor", maybeAncestor, descendant)
	return err == nil
}

// excludeMergeGroupQueuedSiblings filters out sibling pull requests that are
// already part of a batched GitHub Merge Queue commit range (baseSHA..headSHA),
// either because sib.HeadSHA is an ancestor of headSHA or because sib.Number
// appears in the merge-group commit history between baseSHA and headSHA.
func excludeMergeGroupQueuedSiblings(
	ctx context.Context,
	repoDir string,
	env []string,
	baseSHA, headSHA string,
	siblings []SiblingPR,
) []SiblingPR {
	if len(siblings) == 0 {
		return nil
	}
	historyPRs := extractCommitHistoryPRNumbers(ctx, repoDir, env, baseSHA, headSHA)
	out := make([]SiblingPR, 0, len(siblings))
	for _, sib := range siblings {
		if sib.Number > 0 {
			if _, inHistory := historyPRs[sib.Number]; inHistory {
				continue
			}
		}
		if gitIsAncestor(ctx, repoDir, env, sib.HeadSHA, headSHA) {
			continue
		}
		out = append(out, sib)
	}
	return out
}

func extractCommitHistoryPRNumbers(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) map[int]struct{} {
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) || baseSHA == headSHA {
		return nil
	}
	out, err := runHardenedGitBytes(ctx, repoDir, env, nil, "log", "--format=%B", baseSHA+".."+headSHA)
	if err != nil || len(out) == 0 {
		return nil
	}
	return parsePRNumbersFromText(string(out))
}

// parsePRNumbersFromText extracts positive `#<N>` pull request references from
// merge-group commit messages (e.g. `Merge pull request #42 from ...` or
// `feat: title (#42)`).
func parsePRNumbersFromText(text string) map[int]struct{} {
	var found map[int]struct{}
	for i := 0; i < len(text); i++ {
		if text[i] != '#' {
			continue
		}
		if i > 0 {
			prev := text[i-1]
			if (prev >= 'a' && prev <= 'z') || (prev >= 'A' && prev <= 'Z') || (prev >= '0' && prev <= '9') || prev == '_' {
				continue
			}
		}
		start := i + 1
		end := start
		for end < len(text) && text[end] >= '0' && text[end] <= '9' {
			end++
		}
		if end == start {
			continue
		}
		n, err := strconv.Atoi(text[start:end])
		if err != nil || n <= 0 {
			continue
		}
		if found == nil {
			found = make(map[int]struct{})
		}
		found[n] = struct{}{}
		i = end - 1
	}
	return found
}

func computeGitPatchID(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) (string, error) {
	diffBytes, err := runHardenedGitBytes(ctx, repoDir, env, nil, "diff", "--no-ext-diff", "--no-textconv", "--binary", baseSHA, headSHA)
	if err != nil {
		return "", err
	}
	if len(bytes.TrimSpace(diffBytes)) == 0 {
		return "", nil
	}
	outBytes, err := runHardenedGitBytes(ctx, repoDir, env, diffBytes, "patch-id", "--stable")
	if err != nil {
		return "", err
	}
	fields := strings.Fields(string(outBytes))
	if len(fields) == 0 {
		return "", nil
	}
	return fields[0], nil
}

func gitDiffChangedPaths(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) ([]string, error) {
	outBytes, err := runHardenedGitBytes(ctx, repoDir, env, nil, "diff", "--name-only", "-z", "--no-renames", baseSHA, headSHA)
	if err != nil {
		return nil, err
	}
	var paths []string
	for _, raw := range bytes.Split(outBytes, []byte{0}) {
		if len(raw) == 0 {
			continue
		}
		p := string(raw)
		if gitrev.CheckRepoPath(p) == nil {
			paths = append(paths, p)
		}
	}
	sort.Strings(paths)
	return paths, nil
}

// gitMergeTreeCheck runs `git merge-tree --write-tree --name-only --merge-base=<base> <headA> <headB>`.
// Exit 0 means clean merge; exit 1 means 3-way conflict (conflicted paths are extracted safely).
func gitMergeTreeCheck(ctx context.Context, repoDir string, env []string, baseSHA, headA, headB string) (bool, []string, error) {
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
	cmd := exec.CommandContext(ctx, "git", hardened...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = repoDir
	cmd.Env = env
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
		paths := parseMergeTreeConflictPaths(stdout.String())
		return true, paths, nil
	}
	return false, nil, fmt.Errorf("git merge-tree failed: %w", err)
}

func parseMergeTreeConflictPaths(stdout string) []string {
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
		if gitrev.CheckRepoPath(line) != nil {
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

func runHardenedGitBytes(ctx context.Context, repoDir string, env []string, stdin []byte, args ...string) ([]byte, error) {
	hardened := append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
		"-c", "core.quotePath=false",
	}, args...)
	cmd := exec.CommandContext(ctx, "git", hardened...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = repoDir
	cmd.Env = env
	if stdin != nil {
		cmd.Stdin = bytes.NewReader(stdin)
	}
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return nil, fmt.Errorf("git %s timed out", args[0])
	}
	if err != nil {
		return nil, fmt.Errorf("git %s failed: %w", args[0], err)
	}
	return stdout.Bytes(), nil
}

// buildDedupCheckRun renders a privacy-safe, fail-closed `devcouncil/pr-dedup` Check Run.
// Degraded runs ALWAYS conclude as `failure` — never `neutral` or `success`.
func (s *Server) buildDedupCheckRun(ctx context.Context, headSHA string, report DedupReport) CheckRunRequest {
	isDegraded := len(report.Degraded) > 0
	hasDuplicate := false
	hasConflict := false
	duplicateCount := 0
	conflictCount := 0
	for _, ov := range report.Overlaps {
		if ov.DuplicatePatch {
			hasDuplicate = true
			duplicateCount++
		}
		if ov.HasConflict {
			hasConflict = true
			conflictCount++
		}
	}

	conclusion := "success"
	if isDegraded || hasDuplicate || hasConflict {
		conclusion = "failure"
	}

	var title string
	switch {
	case isDegraded:
		title = fmt.Sprintf("DevCouncil PR Dedup: degraded (%d incomplete check(s); failing closed)", len(report.Degraded))
	case hasDuplicate && hasConflict:
		title = fmt.Sprintf("DevCouncil PR Dedup: %d duplicate patch(es) and %d merge conflict(s) detected", duplicateCount, conflictCount)
	case hasDuplicate:
		title = fmt.Sprintf("DevCouncil PR Dedup: duplicate patch detected (%d sibling PR(s))", duplicateCount)
	case hasConflict:
		title = fmt.Sprintf("DevCouncil PR Dedup: 3-way merge conflict detected (%d sibling PR(s))", conflictCount)
	case len(report.Overlaps) > 0:
		title = fmt.Sprintf("DevCouncil PR Dedup: clean merge (%d sibling PR(s) edit overlapping paths)", len(report.Overlaps))
	default:
		title = fmt.Sprintf("DevCouncil PR Dedup: clean (%d open sibling PR(s) checked)", report.InspectedSiblings)
	}

	var b strings.Builder
	b.WriteString("### DevCouncil PR Dedup & Pre-CI Collision Check\n\n")
	fmt.Fprintf(&b, "- **Outcome:** `%s` (`%s`)\n", conclusion, DedupCheckRunName)
	if len(headSHA) >= 12 {
		fmt.Fprintf(&b, "- **Commit:** `%s`\n", headSHA[:12])
	}
	if report.BaseRef != "" {
		fmt.Fprintf(&b, "- **Base branch:** `%s`\n", sanitizeCode(report.BaseRef))
	}
	if report.TargetPatchID != "" && len(report.TargetPatchID) >= 12 {
		fmt.Fprintf(&b, "- **Patch ID:** `%s`\n", report.TargetPatchID[:12])
	}
	fmt.Fprintf(&b, "- **Open sibling PRs inspected:** %d (fetched: %d)\n", report.InspectedSiblings, report.FetchedSiblings)

	if len(report.Overlaps) > 0 {
		b.WriteString("\n#### Overlapping / Conflicting Sibling Pull Requests\n\n")
		b.WriteString("| Sibling PR | Duplicate Patch | 3-Way Conflict | Paths |\n| --- | --- | --- | --- |\n")
		for _, ov := range report.Overlaps {
			dupStr := "no"
			if ov.DuplicatePatch {
				dupStr = "yes"
			}
			confStr := "no"
			if ov.HasConflict {
				confStr = "yes"
			}
			pathsToShow := ov.ConflictPaths
			if len(pathsToShow) == 0 {
				pathsToShow = ov.OverlappingPaths
			}
			var escaped []string
			for i, p := range pathsToShow {
				if i >= 10 {
					escaped = append(escaped, fmt.Sprintf("(+%d more)", len(pathsToShow)-i))
					break
				}
				escaped = append(escaped, prgate.EscapeMarkdownPath(p))
			}
			pathCell := "-"
			if len(escaped) > 0 {
				pathCell = strings.Join(escaped, ", ")
			}
			fmt.Fprintf(&b, "| #%d | %s | %s | %s |\n", ov.Number, dupStr, confStr, pathCell)
		}
	}

	if isDegraded {
		b.WriteString("\n#### Degraded Checks (Failing Closed)\n\n")
		for _, code := range report.Degraded {
			fmt.Fprintf(&b, "- `%s`: pre-CI deduplication check could not complete cleanly.\n", sanitizeCode(code))
		}
	}

	summary := b.String()
	if s.cfg.Scrubber != nil {
		scrubbed, err := s.cfg.Scrubber.Scrub(ctx, summary)
		if err != nil {
			conclusion = "failure"
			title = "DevCouncil PR Dedup: egress scrubbing failed (failing closed)"
			summary = "Egress redaction failed while rendering the PR Dedup summary; failing closed."
		} else {
			summary = scrubbed
		}
	}
	if len(summary) > MaxCheckRunSummaryBytes {
		summary = summary[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
	}

	annotations := buildDedupAnnotations(report)

	return CheckRunRequest{
		Name:       DedupCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:       title,
			Summary:     summary,
			Annotations: annotations,
		},
	}
}

func buildDedupAnnotations(report DedupReport) []CheckRunAnnotation {
	var out []CheckRunAnnotation
	for _, ov := range report.Overlaps {
		if len(out) >= MaxCheckRunAnnotations {
			break
		}
		if ov.HasConflict {
			for _, p := range ov.ConflictPaths {
				if len(out) >= MaxCheckRunAnnotations {
					break
				}
				if gitrev.CheckRepoPath(p) != nil {
					continue
				}
				out = append(out, CheckRunAnnotation{
					Path:            p,
					StartLine:       1,
					EndLine:         1,
					AnnotationLevel: "failure",
					Title:           "devcouncil/pr-dedup/merge-conflict",
					Message:         fmt.Sprintf("3-way merge conflict with open sibling PR #%d.", ov.Number),
				})
			}
			continue
		}
		if ov.DuplicatePatch {
			for _, p := range ov.OverlappingPaths {
				if len(out) >= MaxCheckRunAnnotations {
					break
				}
				if gitrev.CheckRepoPath(p) != nil {
					continue
				}
				out = append(out, CheckRunAnnotation{
					Path:            p,
					StartLine:       1,
					EndLine:         1,
					AnnotationLevel: "failure",
					Title:           "devcouncil/pr-dedup/duplicate-patch",
					Message:         fmt.Sprintf("Identical canonical patch-id as open sibling PR #%d.", ov.Number),
				})
			}
			continue
		}
		for _, p := range ov.OverlappingPaths {
			if len(out) >= MaxCheckRunAnnotations {
				break
			}
			if gitrev.CheckRepoPath(p) != nil {
				continue
			}
			out = append(out, CheckRunAnnotation{
				Path:            p,
				StartLine:       1,
				EndLine:         1,
				AnnotationLevel: "warning",
				Title:           "devcouncil/pr-dedup/overlapping-file",
				Message:         fmt.Sprintf("File is also modified by open sibling PR #%d (clean 3-way merge).", ov.Number),
			})
		}
	}
	return out
}

func buildDegradedDedupCheckRun(headSHA, summary string) CheckRunRequest {
	return CheckRunRequest{
		Name:       DedupCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Dedup: verification degraded (failing closed)",
			Summary: summary,
		},
	}
}
