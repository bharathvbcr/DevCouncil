package prgateapp

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"go/parser"
	"go/scanner"
	"go/token"
	"os/exec"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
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
	Number            int      `json:"number"`
	HeadSHA           string   `json:"head_sha"`
	DuplicatePatch    bool     `json:"duplicate_patch"`
	SemanticDuplicate bool     `json:"semantic_duplicate,omitempty"`
	PatchID           string   `json:"patch_id,omitempty"`
	OverlappingPaths  []string `json:"overlapping_paths,omitempty"`
	HasConflict       bool     `json:"has_conflict"`
	ConflictPaths     []string `json:"conflict_paths,omitempty"`
}

// DedupReport summarizes pre-CI deduplication and merge collision checks.
type DedupReport struct {
	BaseRef           string                       `json:"base_ref,omitempty"`
	BaseSHA           string                       `json:"base_sha"`
	HeadSHA           string                       `json:"head_sha"`
	TargetPatchID     string                       `json:"target_patch_id,omitempty"`
	InspectedSiblings int                          `json:"inspected_siblings"`
	FetchedSiblings   int                          `json:"fetched_siblings"`
	Overlaps          []SiblingOverlap             `json:"overlaps,omitempty"`
	Degraded          []string                     `json:"degraded,omitempty"`
	MergeQueuePlan    *devmap.MergeQueuePlanReport `json:"merge_queue_plan,omitempty"`
	MergeQueueLabels  map[string]string            `json:"merge_queue_labels,omitempty"`
}

// HasBlockingCollision reports whether the dedup report detected a duplicate
// patch, a 3-way merge conflict with any open sibling pull request, or a
// blocking/unverified DevMap Stage 4 merge-queue plan.
func (r DedupReport) HasBlockingCollision() bool {
	for _, ov := range r.Overlaps {
		if ov.DuplicatePatch || ov.HasConflict {
			return true
		}
	}
	return mergeQueuePlanHasConflicts(r.MergeQueuePlan) || mergeQueuePlanIsDegraded(r.MergeQueuePlan)
}

func mergeQueuePlanHasConflicts(plan *devmap.MergeQueuePlanReport) bool {
	if plan == nil {
		return false
	}
	return plan.Status == "conflicts" || (plan.HasConflicts != nil && *plan.HasConflicts)
}

func mergeQueuePlanIsDegraded(plan *devmap.MergeQueuePlanReport) bool {
	if plan == nil {
		return false
	}
	return plan.Status == "degraded" || !plan.Verified
}

func mergeQueueTargetPlacement(plan *devmap.MergeQueuePlanReport, headSHA string) (rank int, batch int, ok bool) {
	if plan == nil {
		return 0, 0, false
	}
	for _, t := range plan.Targets {
		if t.Target == headSHA {
			return t.Rank, t.BatchIndex + 1, true
		}
	}
	return 0, 0, false
}

func formatMergeQueueTitleMeta(plan *devmap.MergeQueuePlanReport, headSHA string) string {
	if plan == nil {
		return ""
	}
	status := sanitizeCode(plan.Status)
	if status == "" {
		status = "unknown"
	}
	if mergeQueuePlanIsDegraded(plan) {
		reason := strings.Join(strings.Fields(strings.ReplaceAll(plan.DegradedReason, "`", "")), " ")
		if len(reason) > 80 {
			reason = reason[:77] + "..."
		}
		if reason != "" {
			return fmt.Sprintf(" [merge-queue: %s, verified=%t, reason=%s]", status, plan.Verified, reason)
		}
		return fmt.Sprintf(" [merge-queue: %s, verified=%t]", status, plan.Verified)
	}
	if rank, batch, ok := mergeQueueTargetPlacement(plan, headSHA); ok {
		return fmt.Sprintf(" [merge-queue: %s, verified=%t, rank %d, batch %d]", status, plan.Verified, rank, batch)
	}
	return fmt.Sprintf(" [merge-queue: %s, verified=%t]", status, plan.Verified)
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
	return runLocalDedupWithDevMap(
		ctx,
		repoDir,
		noAuthGitEnv,
		baseSHA,
		headSHA,
		baseRef,
		fetchedSiblings,
		inspectedCount,
		initialDegraded,
		"",
	)
}

func runLocalDedupWithDevMap(
	ctx context.Context,
	repoDir string,
	noAuthGitEnv []string,
	baseSHA, headSHA, baseRef string,
	fetchedSiblings []SiblingPR,
	inspectedCount int,
	initialDegraded []string,
	devMapBin string,
) DedupReport {
	report := DedupReport{
		BaseRef:           baseRef,
		BaseSHA:           baseSHA,
		HeadSHA:           headSHA,
		InspectedSiblings: inspectedCount,
		FetchedSiblings:   len(fetchedSiblings),
	}
	if len(initialDegraded) > 0 {
		report.Degraded = append(report.Degraded, initialDegraded...)
	}

	if len(fetchedSiblings) == 0 {
		report.Degraded = dedupAndSortStrings(report.Degraded)
		return report
	}

	targetBase := baseSHA
	if mb, err := gitMergeBase(ctx, repoDir, noAuthGitEnv, baseSHA, headSHA); err == nil {
		targetBase = mb
	}

	targetPatchID, err := computeGitPatchID(ctx, repoDir, noAuthGitEnv, targetBase, headSHA)
	if err != nil {
		report.Degraded = append(report.Degraded, "target_patch_id_failed")
	} else {
		report.TargetPatchID = targetPatchID
	}

	targetFiles, err := gitDiffChangedPaths(ctx, repoDir, noAuthGitEnv, targetBase, headSHA)
	if err != nil {
		report.Degraded = append(report.Degraded, "target_diff_paths_failed")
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

		sibBaseRef := sib.BaseSHA
		if !gitrev.IsSHA40(sibBaseRef) {
			sibBaseRef = baseSHA
		}
		sibBase, mbErr := gitMergeBase(ctx, repoDir, noAuthGitEnv, sibBaseRef, sib.HeadSHA)
		if mbErr != nil {
			report.Degraded = append(report.Degraded, fmt.Sprintf("sibling_merge_base_failed_pr_%d", sib.Number))
			continue
		}

		// Merge API-detected overlapping paths with local git diff overlap
		// computed against the sibling's own resolved merge-base.
		overlapSet := make(map[string]struct{}, len(sib.OverlappingPaths))
		for _, p := range sib.OverlappingPaths {
			if gitrev.CheckRepoPath(p) == nil {
				overlapSet[p] = struct{}{}
			}
		}
		var sibFiles []string
		sibFilesOK := false
		if files, err := gitDiffChangedPaths(ctx, repoDir, noAuthGitEnv, sibBase, sib.HeadSHA); err == nil {
			sibFiles = files
			sibFilesOK = true
			for _, p := range files {
				if _, ok := targetFileSet[p]; ok && gitrev.CheckRepoPath(p) == nil {
					overlapSet[p] = struct{}{}
				}
			}
		} else {
			report.Degraded = append(report.Degraded, fmt.Sprintf("sibling_diff_paths_failed_pr_%d", sib.Number))
		}
		if len(overlapSet) > 0 {
			ov.OverlappingPaths = make([]string, 0, len(overlapSet))
			for p := range overlapSet {
				ov.OverlappingPaths = append(ov.OverlappingPaths, p)
			}
			sort.Strings(ov.OverlappingPaths)
		}

		// Compute canonical patch-id for the sibling relative to its resolved merge-base.
		sibPatchID, patchErr := computeGitPatchID(ctx, repoDir, noAuthGitEnv, sibBase, sib.HeadSHA)
		if patchErr != nil {
			report.Degraded = append(report.Degraded, fmt.Sprintf("sibling_patch_id_failed_pr_%d", sib.Number))
		} else {
			ov.PatchID = sibPatchID
			if targetPatchID != "" && sibPatchID != "" && targetPatchID == sibPatchID {
				ov.DuplicatePatch = true
			}
		}

		// Narrow Type-1 exact AST fallback: when `git patch-id --stable` differs
		// on sibling PRs that modify the exact same non-empty file set, compare
		// comment-immune Type-1 exact AST signatures. Rename-only (Type-2) and
		// partial-overlap PRs remain unaffected.
		if !ov.DuplicatePatch && len(targetFiles) > 0 && sibFilesOK && equalStringSlices(targetFiles, sibFiles) {
			if exactASTDuplicatePRs(ctx, repoDir, noAuthGitEnv, headSHA, sib.HeadSHA, targetFiles, devMapBin) {
				ov.DuplicatePatch = true
				ov.SemanticDuplicate = true
			}
		}

		// Quarantined 3-way merge-tree check against the common ancestor of
		// headSHA and sib.HeadSHA (no index or working tree mutation).
		commonBase, commonErr := gitMergeBase(ctx, repoDir, noAuthGitEnv, headSHA, sib.HeadSHA)
		if commonErr != nil {
			report.Degraded = append(report.Degraded, fmt.Sprintf("sibling_merge_base_failed_pr_%d", sib.Number))
		} else {
			hasConflict, conflictPaths, mergeErr := gitMergeTreeCheck(ctx, repoDir, noAuthGitEnv, commonBase, headSHA, sib.HeadSHA)
			if mergeErr != nil {
				report.Degraded = append(report.Degraded, fmt.Sprintf("merge_tree_failed_pr_%d", sib.Number))
			} else if hasConflict {
				ov.HasConflict = true
				ov.ConflictPaths = conflictPaths
			}
		}

		if ov.DuplicatePatch || ov.HasConflict || len(ov.OverlappingPaths) > 0 {
			report.Overlaps = append(report.Overlaps, ov)
		}
	}

	report.Degraded = dedupAndSortStrings(report.Degraded)
	return report
}

func gitMergeBase(ctx context.Context, repoDir string, env []string, revA, revB string) (string, error) {
	outBytes, err := runHardenedGitBytes(ctx, repoDir, env, nil, "merge-base", revA, revB)
	if err != nil {
		return "", err
	}
	mb := strings.TrimSpace(string(outBytes))
	if !gitrev.IsSHA40(mb) {
		return "", fmt.Errorf("git merge-base returned invalid commit SHA %q", mb)
	}
	return mb, nil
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

func equalStringSlices(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

// exactASTDuplicatePRs checks whether two revisions with identical changed-file
// sets are exact Type-1 semantic duplicates (differing only by comments or
// whitespace). It never performs Type-2 rename-immune matching or Type-3 fuzzy
// similarity, and fails closed (returns false) on any parse error, missing
// grammar, or mismatch.
func exactASTDuplicatePRs(
	ctx context.Context,
	repoDir string,
	env []string,
	headA, headB string,
	paths []string,
	devMapBin string,
) bool {
	if len(paths) == 0 {
		return false
	}
	if strings.TrimSpace(devMapBin) != "" {
		dm := devmap.New(devMapBin, repoDir)
		dm.Env = env
		sigsA, errA := dm.SymbolSignatures(ctx, headA, paths)
		sigsB, errB := dm.SymbolSignatures(ctx, headB, paths)
		if errA == nil && errB == nil && sigsA != nil && sigsB != nil {
			mapA := make(map[string]devmap.FileSignatures, len(sigsA.Files))
			for _, f := range sigsA.Files {
				mapA[f.Path] = f
			}
			mapB := make(map[string]devmap.FileSignatures, len(sigsB.Files))
			for _, f := range sigsB.Files {
				mapB[f.Path] = f
			}
			for _, p := range paths {
				fa, okA := mapA[p]
				fb, okB := mapB[p]
				if !okA || !okB {
					return false
				}
				if fa.ParseOutcome == "missing" && fb.ParseOutcome == "missing" {
					continue
				}
				if fa.ParseOutcome == "missing" || fb.ParseOutcome == "missing" {
					return false
				}
				if fa.ParseOutcome == "clean" && fb.ParseOutcome == "clean" && fa.FileExact != "" && fb.FileExact != "" {
					if fa.Language != fb.Language || fa.FileExact != fb.FileExact || !symbolSignatureRowsEqual(fa.Symbols, fb.Symbols) {
						return false
					}
					continue
				}
				// Non-AST or unparsed file: require exact raw blob equality.
				if !gitBlobsEqual(ctx, repoDir, env, headA, headB, p) {
					return false
				}
			}
			return true
		}
		// If devmap signatures failed, fall through to fail-closed check below.
	}

	// Pure-Go Type-1 exact AST fallback for `.go` files when devmap is absent.
	for _, p := range paths {
		blobA, existsA, errA := gitShowBlob(ctx, repoDir, env, headA, p)
		blobB, existsB, errB := gitShowBlob(ctx, repoDir, env, headB, p)
		if errA != nil || errB != nil {
			return false
		}
		if !existsA && !existsB {
			continue
		}
		if existsA != existsB {
			return false
		}
		if bytes.Equal(blobA, blobB) {
			continue
		}
		if strings.HasSuffix(strings.ToLower(p), ".go") {
			normA, okA := canonicalGoType1AST(p, blobA)
			normB, okB := canonicalGoType1AST(p, blobB)
			if !okA || !okB || !bytes.Equal(normA, normB) {
				return false
			}
			continue
		}
		return false
	}
	return true
}

func symbolSignatureRowsEqual(a, b []devmap.SymbolSignatureRow) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i].Name != b[i].Name ||
			a[i].QualifiedName != b[i].QualifiedName ||
			a[i].Kind != b[i].Kind ||
			a[i].DeclarationHash != b[i].DeclarationHash ||
			a[i].BodyExact != b[i].BodyExact {
			return false
		}
	}
	return true
}

func gitShowBlob(ctx context.Context, repoDir string, env []string, rev, relPath string) ([]byte, bool, error) {
	spec := rev + ":" + relPath
	out, err := runHardenedGitBytes(ctx, repoDir, env, nil, "cat-file", "-e", spec)
	_ = out
	if err != nil {
		// Distinguish absent path from other git errors by checking rev existence.
		if _, revErr := runHardenedGitBytes(ctx, repoDir, env, nil, "rev-parse", "--verify", rev+"^{commit}"); revErr != nil {
			return nil, false, revErr
		}
		return nil, false, nil
	}
	blob, err := runHardenedGitBytes(ctx, repoDir, env, nil, "show", spec)
	if err != nil {
		return nil, false, err
	}
	return blob, true, nil
}

func gitBlobsEqual(ctx context.Context, repoDir string, env []string, headA, headB, relPath string) bool {
	blobA, existsA, errA := gitShowBlob(ctx, repoDir, env, headA, relPath)
	blobB, existsB, errB := gitShowBlob(ctx, repoDir, env, headB, relPath)
	if errA != nil || errB != nil || existsA != existsB {
		return false
	}
	return bytes.Equal(blobA, blobB)
}

// canonicalGoType1AST verifies valid Go syntax via go/parser and hashes the
// comment-immune, whitespace-immune Type-1 exact token stream (preserving every
// keyword, operator, identifier, and literal).
func canonicalGoType1AST(filename string, src []byte) ([]byte, bool) {
	fset := token.NewFileSet()
	if _, err := parser.ParseFile(fset, filename, src, 0); err != nil {
		return nil, false
	}
	sf := token.NewFileSet().AddFile(filename, -1, len(src))
	var s scanner.Scanner
	var scanErr bool
	s.Init(sf, src, func(_ token.Position, _ string) { scanErr = true }, 0)
	h := sha256.New()
	for {
		_, tok, lit := s.Scan()
		if tok == token.EOF {
			break
		}
		if tok == token.COMMENT {
			continue
		}
		fmt.Fprintf(h, "%d\x00%s\n", tok, lit)
	}
	if scanErr {
		return nil, false
	}
	return h.Sum(nil), true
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

	planDegraded := mergeQueuePlanIsDegraded(report.MergeQueuePlan)
	planHasConflicts := mergeQueuePlanHasConflicts(report.MergeQueuePlan)
	planMeta := formatMergeQueueTitleMeta(report.MergeQueuePlan, headSHA)

	conclusion := "success"
	if isDegraded || planDegraded || hasDuplicate || hasConflict || planHasConflicts {
		conclusion = "failure"
	}

	var title string
	switch {
	case isDegraded:
		title = fmt.Sprintf("DevCouncil PR Dedup: degraded (%d incomplete check(s); failing closed)%s", len(report.Degraded), planMeta)
	case hasDuplicate && hasConflict:
		title = fmt.Sprintf("DevCouncil PR Dedup: %d duplicate patch(es) and %d merge conflict(s) detected%s", duplicateCount, conflictCount, planMeta)
	case hasDuplicate:
		title = fmt.Sprintf("DevCouncil PR Dedup: duplicate patch detected (%d sibling PR(s))%s", duplicateCount, planMeta)
	case hasConflict:
		title = fmt.Sprintf("DevCouncil PR Dedup: 3-way merge conflict detected (%d sibling PR(s))%s", conflictCount, planMeta)
	case planDegraded:
		title = fmt.Sprintf("DevCouncil PR Dedup: merge-queue plan degraded (failing closed)%s", planMeta)
	case planHasConflicts:
		title = fmt.Sprintf("DevCouncil PR Dedup: merge-queue semantic conflict(s) detected (%d pair(s); failing closed)%s", len(report.MergeQueuePlan.ConflictMatrix), planMeta)
	case len(report.Overlaps) > 0:
		title = fmt.Sprintf("DevCouncil PR Dedup: clean merge (%d sibling PR(s) edit overlapping paths)%s", len(report.Overlaps), planMeta)
	default:
		title = fmt.Sprintf("DevCouncil PR Dedup: clean (%d open sibling PR(s) checked)%s", report.InspectedSiblings, planMeta)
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

	if report.MergeQueuePlan != nil {
		renderMergeQueuePlanMarkdown(&b, report.MergeQueuePlan, report.MergeQueueLabels)
	}

	summary := b.String()
	scrubbed, err := s.cfg.Scrubber.Scrub(ctx, summary)
	if err != nil {
		return CheckRunRequest{
			Name:       DedupCheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil PR Dedup: egress scrubbing failed (failing closed)",
				Summary: "Egress redaction failed while rendering the PR Dedup summary; failing closed.",
			},
		}
	}
	scrubbedTitle, err := s.cfg.Scrubber.Scrub(ctx, title)
	if err != nil {
		return CheckRunRequest{
			Name:       DedupCheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil PR Dedup: egress scrubbing failed (failing closed)",
				Summary: "Egress redaction failed while rendering the PR Dedup title; failing closed.",
			},
		}
	}
	title = scrubbedTitle
	summary = enforceMaxSummaryBytes(scrubbed)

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
				msg := fmt.Sprintf("Identical canonical patch-id as open sibling PR #%d.", ov.Number)
				if ov.SemanticDuplicate {
					msg = fmt.Sprintf("Exact Type-1 AST semantic duplicate of open sibling PR #%d.", ov.Number)
				}
				out = append(out, CheckRunAnnotation{
					Path:            p,
					StartLine:       1,
					EndLine:         1,
					AnnotationLevel: "failure",
					Title:           "devcouncil/pr-dedup/duplicate-patch",
					Message:         msg,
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

func formatMergeQueueTarget(target string, labels map[string]string) string {
	if label, ok := labels[target]; ok && strings.TrimSpace(label) != "" {
		return sanitizeCode(label)
	}
	if len(target) >= 12 {
		return sanitizeCode(target[:12])
	}
	return sanitizeCode(target)
}

func renderMergeQueuePlanMarkdown(b *strings.Builder, plan *devmap.MergeQueuePlanReport, labels map[string]string) {
	b.WriteString("\n#### DevMap Merge Queue Plan\n\n")
	fmt.Fprintf(b, "- **Planner status:** `%s` (verified: `%t`)\n", sanitizeCode(plan.Status), plan.Verified)
	if plan.Truncated {
		b.WriteString("- **Truncated:** `true` (bounded by sibling/target cap or wall-clock budget)\n")
	}
	if plan.DegradedReason != "" {
		fmt.Fprintf(b, "- **Fallback:** %s\n", sanitizeCode(plan.DegradedReason))
	}
	if !plan.Verified || plan.Status == "degraded" {
		b.WriteString("- **Remediation:** Failing closed because the DevMap merge-queue plan is unverified or degraded. Rebuild the DevMap CSR index with `devmap build` and re-run checks.\n")
		return
	}

	if len(plan.Targets) > 0 {
		b.WriteString("\n**Recommended Merge Order (Lowest Risk First)**\n\n")
		b.WriteString("| Rank | Target | Risk | Tier | Blast Radius | Conflicts | Batch |\n| --- | --- | --- | --- | --- | --- | --- |\n")
		for _, t := range plan.Targets {
			fmt.Fprintf(
				b,
				"| %d | `%s` | %d | `%s` | %d | %d | Batch %d |\n",
				t.Rank,
				formatMergeQueueTarget(t.Target, labels),
				t.RiskScore,
				sanitizeCode(t.RiskTier),
				t.BlastRadius,
				t.ConflictDegree,
				t.BatchIndex+1,
			)
		}
	}

	if len(plan.ConflictMatrix) > 0 {
		b.WriteString("\n**Semantic Conflict Matrix**\n\n")
		b.WriteString("| Pair | Relation | Direct | Add/Add | 1-Hop |\n| --- | --- | --- | --- | --- |\n")
		for _, edge := range plan.ConflictMatrix {
			fmt.Fprintf(
				b,
				"| `%s` <-> `%s` | `%s` | %d | %d | %d |\n",
				formatMergeQueueTarget(edge.TargetA, labels),
				formatMergeQueueTarget(edge.TargetB, labels),
				sanitizeCode(edge.Relation),
				edge.DirectSymbolOverlap,
				edge.PathAddAddCollisions,
				edge.CallerCalleeLinks,
			)
		}
	}

	if len(plan.CompatibleBatches) > 0 {
		b.WriteString("\n**Compatible Batches**\n\n")
		for _, batch := range plan.CompatibleBatches {
			var members []string
			for _, m := range batch.Targets {
				members = append(members, "`"+formatMergeQueueTarget(m, labels)+"`")
			}
			fmt.Fprintf(
				b,
				"- **Batch %d** (max risk %d): %s\n",
				batch.BatchIndex+1,
				batch.MaxRiskScore,
				strings.Join(members, ", "),
			)
		}
	}
}
