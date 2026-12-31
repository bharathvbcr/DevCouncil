package prgateapp

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"go/parser"
	"go/scanner"
	"go/token"
	"hash"
	"io"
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
	Number               int      `json:"number"`
	HeadSHA              string   `json:"head_sha"`
	DuplicatePatch       bool     `json:"duplicate_patch"`
	PatchID              string   `json:"patch_id,omitempty"`
	ASTMatchKind         string   `json:"ast_match_kind,omitempty"`
	Type1ASTDuplicate    bool     `json:"type1_ast_duplicate,omitempty"`
	Type2StructuralMatch bool     `json:"type2_structural_match,omitempty"`
	Type3NearClone       bool     `json:"type3_near_clone,omitempty"`
	SimilarityScore      float64  `json:"similarity_score,omitempty"`
	SafeAutoClose        bool     `json:"safe_auto_close,omitempty"`
	OverlappingPaths     []string `json:"overlapping_paths,omitempty"`
	HasConflict          bool     `json:"has_conflict"`
	ConflictPaths        []string `json:"conflict_paths,omitempty"`

	// PatchIDOnlyMatch marks an equal patch-id whose change is not the same one,
	// or could not be shown to be. It is advisory and never set with DuplicatePatch.
	PatchIDOnlyMatch bool `json:"patch_id_only_match,omitempty"`
}

// DedupReport summarizes pre-CI deduplication and merge collision checks.
type DedupReport struct {
	BaseRef           string                       `json:"base_ref,omitempty"`
	BaseSHA           string                       `json:"base_sha"`
	HeadSHA           string                       `json:"head_sha"`
	TargetPatchID     string                       `json:"target_patch_id,omitempty"`
	TargetType1Hash   string                       `json:"target_type1_hash,omitempty"`
	TargetType2Hash   string                       `json:"target_type2_hash,omitempty"`
	InspectedSiblings int                          `json:"inspected_siblings"`
	FetchedSiblings   int                          `json:"fetched_siblings"`
	Overlaps          []SiblingOverlap             `json:"overlaps,omitempty"`
	Degraded          []string                     `json:"degraded,omitempty"`
	MergeQueuePlan    *devmap.MergeQueuePlanReport `json:"merge_queue_plan,omitempty"`
	MergeQueueLabels  map[string]string            `json:"merge_queue_labels,omitempty"`

	// Advisory holds codes for optional comparisons that did not run. Unlike
	// Degraded they never fail the check.
	Advisory []string `json:"advisory,omitempty"`
}

// HasBlockingCollision reports whether the dedup report detected a duplicate
// patch (the same change by patch-id and resulting tree, or a safe Type-1 AST
// duplicate), a 3-way merge conflict with any open sibling pull request, or a
// blocking/unverified DevMap Stage 4 merge-queue plan. Type-2 structural matches
// and Type-3 MinHash near-clones are advisory only and do not trigger auto-close
// or blocking collision.
func (r DedupReport) HasBlockingCollision() bool {
	for _, ov := range r.Overlaps {
		if ov.DuplicatePatch || ov.HasConflict {
			return true
		}
	}
	return mergeQueuePlanHasConflicts(r.MergeQueuePlan, r.HeadSHA) || mergeQueuePlanIsDegraded(r.MergeQueuePlan)
}

// mergeQueuePlanHasConflicts reports a conflict that blocks headSHA. A sibling
// that no longer merges into the base is shown but does not block by itself;
// its conflicts with other targets do, like any pair's.
func mergeQueuePlanHasConflicts(plan *devmap.MergeQueuePlanReport, headSHA string) bool {
	if plan == nil || plan.OnlyOtherBaseConflicts(headSHA) {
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

// mergeQueueTargetPlacement returns the target's rank and its 1-based batch, or
// why it is in no batch.
func mergeQueueTargetPlacement(plan *devmap.MergeQueuePlanReport, headSHA string) (rank int, placement string, ok bool) {
	if plan == nil {
		return 0, "", false
	}
	for _, t := range plan.Targets {
		if t.Target == headSHA {
			if excluded := t.Exclusion(); excluded != "" {
				return t.Rank, excluded, true
			}
			return t.Rank, fmt.Sprintf("batch %d", t.BatchIndex+1), true
		}
	}
	return 0, "", false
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
		reason := prgate.RedactMergeQueuePlan(plan).DegradedReason
		reason = strings.Join(strings.Fields(strings.ReplaceAll(reason, "`", "")), " ")
		if len(reason) > 80 {
			reason = reason[:77] + "..."
		}
		if reason != "" {
			return fmt.Sprintf(" [merge-queue: %s, verified=%t, reason=%s]", status, plan.Verified, reason)
		}
		return fmt.Sprintf(" [merge-queue: %s, verified=%t]", status, plan.Verified)
	}
	if plan.OnlyOtherBaseConflicts(headSHA) {
		status = fmt.Sprintf("%d sibling(s) conflict with the base, not blocking", len(plan.BaseConflicts))
	}
	if rank, placement, ok := mergeQueueTargetPlacement(plan, headSHA); ok {
		return fmt.Sprintf(" [merge-queue: %s, verified=%t, rank %d, %s]", status, plan.Verified, rank, placement)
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
		"",
		baseSHA,
		headSHA,
		baseRef,
		fetchedSiblings,
		inspectedCount,
		initialDegraded,
	)
}

// runLocalDedupWithDevMap runs 2-stage PR deduplication strictly locally:
// Stage 1 runs fast `git patch-id --stable` matching, confirmed by comparing the
// trees both changes produce on one base; Stage 2 invokes
// `devmap diff-fingerprint --json` on non-matching sibling PRs when devmapBin
// is provided, recording Type-1 exact AST matches, Type-2 structural matches,
// and Type-3 MinHash Jaccard near-clones.
func runLocalDedupWithDevMap(
	ctx context.Context,
	repoDir string,
	noAuthGitEnv []string,
	devmapBin string,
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
	if len(initialDegraded) > 0 {
		report.Degraded = append(report.Degraded, initialDegraded...)
	}

	targetBase := baseSHA
	if mb, err := gitMergeBase(ctx, repoDir, noAuthGitEnv, baseSHA, headSHA); err == nil {
		targetBase = mb
	} else {
		// The base tip also holds changes the pull request did not make, so a
		// comparison against it must not read as a complete check.
		report.Degraded = append(report.Degraded, "target_merge_base_failed")
	}

	targetPatchID, patchIDErr := computeGitPatchID(ctx, repoDir, noAuthGitEnv, targetBase, headSHA)
	if patchIDErr == nil {
		report.TargetPatchID = targetPatchID
	}

	if len(fetchedSiblings) == 0 {
		report.Degraded = dedupAndSortStrings(report.Degraded)
		return report
	}

	if patchIDErr != nil {
		report.Degraded = append(report.Degraded, "target_patch_id_failed")
	}
	targetFiles, targetFilesErr := gitDiffChangedPaths(ctx, repoDir, noAuthGitEnv, targetBase, headSHA)
	if targetFilesErr != nil {
		report.Degraded = append(report.Degraded, "target_diff_paths_failed")
	}
	targetFileSet := make(map[string]struct{}, len(targetFiles))
	for _, p := range targetFiles {
		targetFileSet[p] = struct{}{}
	}

	var (
		dmClient         *devmap.Client
		targetFP         *devmap.DiffFingerprint
		targetFPComputed bool
	)
	if strings.TrimSpace(devmapBin) != "" {
		dmClient = devmap.New(devmapBin, repoDir)
		// devmap parses an untrusted checkout: it gets the checkout's allowlisted
		// environment, never the server's, which holds the webhook secret.
		if noAuthGitEnv != nil {
			dmClient.Env = append(append([]string(nil), noAuthGitEnv...), "GOTOOLCHAIN=local")
		}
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
		sibFiles, sibFilesErr := gitDiffChangedPaths(ctx, repoDir, noAuthGitEnv, sibBase, sib.HeadSHA)
		if sibFilesErr == nil {
			for _, p := range sibFiles {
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

		// Stage 1: Compute canonical patch-id for the sibling relative to its resolved merge-base.
		sibPatchID, patchErr := computeGitPatchID(ctx, repoDir, noAuthGitEnv, sibBase, sib.HeadSHA)
		if patchErr != nil {
			report.Degraded = append(report.Degraded, fmt.Sprintf("sibling_patch_id_failed_pr_%d", sib.Number))
		} else {
			ov.PatchID = sibPatchID
			if targetPatchID != "" && targetPatchID == sibPatchID {
				same, sameErr := sameChangeOnBase(ctx, repoDir, noAuthGitEnv, targetBase, headSHA, sibBase, sib.HeadSHA)
				switch {
				case sameErr != nil:
					report.Degraded = append(report.Degraded, fmt.Sprintf("sibling_duplicate_check_failed_pr_%d", sib.Number))
				case same:
					ov.DuplicatePatch = true
					ov.SafeAutoClose = true
					ov.SimilarityScore = 1.0
				default:
					ov.PatchIDOnlyMatch = true
				}
			}
		}

		// Stage 2: AST diff-fingerprint comparison on non-matching patch-ids or overlapping paths.
		// An equal patch-id that Stage 1 could not confirm stays advisory: only the
		// whole-file token comparison below may still call it a duplicate.
		var sibFP *devmap.DiffFingerprint
		if !ov.DuplicatePatch && !ov.PatchIDOnlyMatch && dmClient != nil && (len(ov.OverlappingPaths) > 0 || targetPatchID != sibPatchID) {
			if !targetFPComputed {
				targetFPComputed = true
				if fp, fpErr := dmClient.DiffFingerprint(ctx, targetBase, headSHA); fpErr == nil {
					targetFP = fp
					report.TargetType1Hash = fp.Type1Hash
					report.TargetType2Hash = fp.Type2Hash
				} else {
					report.Advisory = append(report.Advisory, "target_fingerprint_failed")
				}
			}
			if targetFP != nil {
				fp, fpErr := dmClient.DiffFingerprint(ctx, sibBase, sib.HeadSHA)
				if fpErr != nil {
					report.Advisory = append(report.Advisory, fmt.Sprintf("sibling_fingerprint_failed_pr_%d", sib.Number))
				} else {
					sibFP = fp
					cmp := devmap.CompareDiffFingerprints(targetFP, sibFP, devmap.DefaultType3JaccardThreshold)
					switch cmp.MatchKind {
					case devmap.DiffMatchType1Exact:
						ov.ASTMatchKind = string(cmp.MatchKind)
						ov.Type1ASTDuplicate = true
						ov.SimilarityScore = cmp.SketchJaccard
						ov.SafeAutoClose = cmp.SafeAutoClose
						if cmp.SafeAutoClose {
							ov.DuplicatePatch = true
						}
					case devmap.DiffMatchType2Structural:
						ov.ASTMatchKind = string(cmp.MatchKind)
						ov.Type2StructuralMatch = true
						ov.SimilarityScore = cmp.SketchJaccard
						ov.SafeAutoClose = false
					case devmap.DiffMatchType3NearClone:
						ov.ASTMatchKind = string(cmp.MatchKind)
						ov.Type3NearClone = true
						ov.SimilarityScore = cmp.SketchJaccard
						ov.SafeAutoClose = false
					}
				}
			}
		}

		// Stage 2 fallback: without a DevMap fingerprint for both sides, sibling
		// PRs that change exactly the same Go files are compared by their
		// comment- and whitespace-immune Go token streams (Type-1 only). Any
		// non-Go file, parse error or path mismatch fails closed to no match.
		if !ov.DuplicatePatch && (targetFP == nil || sibFP == nil) && targetFilesErr == nil && sibFilesErr == nil &&
			len(targetFiles) > 0 && sameStringSet(targetFiles, sibFiles) &&
			goType1DuplicatePRs(ctx, repoDir, noAuthGitEnv, headSHA, sib.HeadSHA, targetFiles) {
			// Every file is byte-equal or Go-token-equal, the same guarantee
			// DevMap's Type-1 match gives before it allows a safe auto-close.
			ov.ASTMatchKind = string(devmap.DiffMatchType1Exact)
			ov.Type1ASTDuplicate = true
			ov.SimilarityScore = 1.0
			ov.SafeAutoClose = true
			ov.DuplicatePatch = true
			ov.PatchIDOnlyMatch = false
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

		if ov.DuplicatePatch || ov.Type1ASTDuplicate || ov.Type2StructuralMatch || ov.Type3NearClone || ov.HasConflict || len(ov.OverlappingPaths) > 0 {
			report.Overlaps = append(report.Overlaps, ov)
		}
	}

	report.Degraded = dedupAndSortStrings(report.Degraded)
	report.Advisory = dedupAndSortStrings(report.Advisory)
	return report
}

// sameChangeOnBase reports whether the sibling's change (sibBase..sibHead),
// applied to targetBase, gives exactly the target's tree. An equal patch-id does
// not show that: it ignores whitespace and line numbers, so one line added to
// two different sections has a single id. A change that does not apply cleanly
// is not shown to be the same.
func sameChangeOnBase(ctx context.Context, repoDir string, env []string, targetBase, headSHA, sibBase, sibHead string) (bool, error) {
	targetTree, err := runHardenedGitBytes(ctx, repoDir, env, maxGitOutputBytes, "rev-parse", "--verify", headSHA+"^{tree}")
	if err != nil {
		return false, err
	}
	sibTree, err := runHardenedGitBytes(ctx, repoDir, env, maxGitOutputBytes,
		"merge-tree", "--write-tree", "--no-messages", "--merge-base="+sibBase, targetBase, sibHead)
	if err != nil {
		// merge-tree exits 1 for a conflict and higher for a failure.
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) && exitErr.ExitCode() == 1 {
			return false, nil
		}
		return false, err
	}
	return bytes.Equal(bytes.TrimSpace(targetTree), bytes.TrimSpace(sibTree)), nil
}

// previousPaths returns the valid old paths of the renamed files in files.
func previousPaths(files []PullRequestFile) []string {
	var out []string
	for _, f := range files {
		if f.Status == "renamed" && f.PreviousFilename != "" && gitrev.CheckRepoPath(f.PreviousFilename) == nil {
			out = append(out, f.PreviousFilename)
		}
	}
	return out
}

// renamedFromPaths fetches the old paths of a pull request's renamed files. An
// edit to the old path of a file another pull request renames can conflict with
// it, and GraphQL reports only the new path.
func (s *Server) renamedFromPaths(ctx context.Context, token string, job prGateJob, pullNumber int) ([]string, error) {
	files, err := s.cfg.GitHub.ListPullRequestFiles(ctx, token, job.owner, job.repoName, pullNumber, MaxPRFilesPerPR)
	if err != nil {
		return nil, err
	}
	return previousPaths(files), nil
}

// sharedPaths returns the distinct paths that are in set, in their given order.
func sharedPaths(paths []string, set map[string]struct{}) []string {
	var shared []string
	seen := make(map[string]struct{})
	for _, path := range paths {
		if _, ok := set[path]; !ok {
			continue
		}
		if _, dup := seen[path]; !dup {
			seen[path] = struct{}{}
			shared = append(shared, path)
		}
	}
	return shared
}

// sameStringSet reports whether a and b hold the same strings, ignoring order.
func sameStringSet(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	set := make(map[string]int, len(a))
	for _, p := range a {
		set[p]++
	}
	for _, p := range b {
		if set[p] == 0 {
			return false
		}
		set[p]--
	}
	return true
}

// goType1DuplicatePRs reports whether headA and headB differ only by comments
// or whitespace in every listed path. Only .go files can match by tokens; any
// other differing file, a parse error, or a path present on one side only
// fails closed. Type-2 renames and Type-3 near clones are never matched here.
func goType1DuplicatePRs(ctx context.Context, repoDir string, env []string, headA, headB string, paths []string) bool {
	for _, p := range paths {
		blobA, existsA, errA := gitShowBlob(ctx, repoDir, env, headA, p)
		blobB, existsB, errB := gitShowBlob(ctx, repoDir, env, headB, p)
		if errA != nil || errB != nil || existsA != existsB {
			return false
		}
		if !existsA || bytes.Equal(blobA, blobB) {
			continue
		}
		if !strings.HasSuffix(strings.ToLower(p), ".go") {
			return false
		}
		normA, okA := canonicalGoType1AST(p, blobA)
		normB, okB := canonicalGoType1AST(p, blobB)
		if !okA || !okB || !bytes.Equal(normA, normB) {
			return false
		}
	}
	return true
}

// gitShowBlob returns the bytes of relPath at rev, and whether it exists there.
func gitShowBlob(ctx context.Context, repoDir string, env []string, rev, relPath string) ([]byte, bool, error) {
	spec := rev + ":" + relPath
	if _, err := runHardenedGitBytes(ctx, repoDir, env, maxGitOutputBytes, "cat-file", "-e", spec); err != nil {
		// Distinguish an absent path from other git errors by checking the revision.
		if _, revErr := runHardenedGitBytes(ctx, repoDir, env, maxGitOutputBytes, "rev-parse", "--verify", rev+"^{commit}"); revErr != nil {
			return nil, false, revErr
		}
		return nil, false, nil
	}
	blob, err := runHardenedGitBytes(ctx, repoDir, env, maxGitOutputBytes, "show", spec)
	if err != nil {
		return nil, false, err
	}
	return blob, true, nil
}

// canonicalGoType1AST verifies valid Go syntax via go/parser and hashes the
// comment-immune, whitespace-immune Type-1 token stream (every keyword,
// operator, identifier and literal is kept).
func canonicalGoType1AST(filename string, src []byte) ([]byte, bool) {
	if _, err := parser.ParseFile(token.NewFileSet(), filename, src, 0); err != nil {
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

func gitMergeBase(ctx context.Context, repoDir string, env []string, revA, revB string) (string, error) {
	outBytes, err := runHardenedGitBytes(ctx, repoDir, env, maxGitOutputBytes, "merge-base", revA, revB)
	if err != nil {
		return "", err
	}
	mb := strings.TrimSpace(string(outBytes))
	if !gitrev.IsSHA40(mb) {
		return "", fmt.Errorf("git merge-base returned invalid commit SHA %q", mb)
	}
	return mb, nil
}

// computeGitPatchID returns the `git patch-id --stable` of the diff between two
// commits, or "" when they do not differ. The diff is piped, not buffered.
func computeGitPatchID(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) (string, error) {
	pr, pw := io.Pipe()
	diffDone := make(chan error, 1)
	go func() {
		err := streamGitDiff(ctx, repoDir, env, pw, baseSHA, headSHA)
		// A failed diff fails patch-id's stdin rather than ending it early.
		_ = pw.CloseWithError(err)
		diffDone <- err
	}()
	stdout := &proc.CappedBuffer{Limit: 4096}
	patchErr := streamHardenedGit(ctx, repoDir, env, pr, stdout, "patch-id", "--stable")
	// Unblock the diff if patch-id stopped reading before its end.
	_ = pr.Close()
	diffErr := <-diffDone
	if patchErr != nil {
		return "", patchErr
	}
	if diffErr != nil {
		return "", diffErr
	}
	fields := strings.Fields(stdout.String())
	if len(fields) == 0 {
		return "", nil
	}
	return fields[0], nil
}

// computeExactDiffDigest computes an exact, whitespace-sensitive SHA-256 digest
// of hardened `git diff --no-ext-diff --no-textconv --binary <baseSHA> <headSHA>`.
// Unlike computeGitPatchID (which uses whitespace-blind `git patch-id --stable`
// for Stage 1 duplicate PR detection), any whitespace, indentation, or hunk
// change produces a distinct digest for verdict cache keying.
func computeExactDiffDigest(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) (string, error) {
	digest := &countingHash{Hash: sha256.New()}
	if err := streamGitDiff(ctx, repoDir, env, digest, baseSHA, headSHA); err != nil {
		return "", err
	}
	if digest.n == 0 {
		return "", nil
	}
	return hex.EncodeToString(digest.Sum(nil)), nil
}

// countingHash is a hash that knows whether anything was written to it.
type countingHash struct {
	hash.Hash
	n int64
}

func (h *countingHash) Write(p []byte) (int, error) {
	n, err := h.Hash.Write(p)
	h.n += int64(n)
	return n, err
}

func gitDiffChangedPaths(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) ([]string, error) {
	outBytes, err := runHardenedGitBytes(ctx, repoDir, env, maxGitOutputBytes, "diff", "--name-only", "-z", "--no-renames", baseSHA, headSHA)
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

// gitDiffChangedPathsStrict lists changed paths between baseSHA and headSHA and
// fails closed with an error if any path is rejected by gitrev.CheckRepoPath.
func gitDiffChangedPathsStrict(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) ([]string, error) {
	outBytes, err := runHardenedGitBytes(ctx, repoDir, env, maxGitOutputBytes, "diff", "--name-only", "-z", "--no-renames", baseSHA, headSHA)
	if err != nil {
		return nil, err
	}
	var paths []string
	for _, raw := range bytes.Split(outBytes, []byte{0}) {
		if len(raw) == 0 {
			continue
		}
		p := string(raw)
		if err := gitrev.CheckRepoPath(p); err != nil {
			return nil, fmt.Errorf("changed path rejected by CheckRepoPath: %w", err)
		}
		paths = append(paths, p)
	}
	sort.Strings(paths)
	return paths, nil
}

// gitMergeTreeCheck runs `git merge-tree --write-tree --name-only --merge-base=<base> <headA> <headB>`.
// Exit 0 means clean merge; exit 1 means 3-way conflict (conflicted paths are extracted safely).
func gitMergeTreeCheck(ctx context.Context, repoDir string, env []string, baseSHA, headA, headB string) (bool, []string, error) {
	return gitrev.MergeTreeCheck(ctx, repoDir, env, baseSHA, headA, headB)
}

func parseMergeTreeConflictPaths(stdout string) []string {
	return gitrev.ParseMergeTreeConflictPaths(stdout)
}

// maxGitOutputBytes bounds what one git command may buffer in memory. The
// buffered commands print a commit, a path list or one blob, and GitHub refuses
// blobs over 100 MiB, so no legitimate pull request reaches it. Diffs, which add
// up every file of an untrusted commit, are streamed instead.
const maxGitOutputBytes = 100 << 20

// runHardenedGitBytes runs one hardened git command and returns its stdout. More
// than limit bytes is an error, never a truncated result.
func runHardenedGitBytes(ctx context.Context, repoDir string, env []string, limit int, args ...string) ([]byte, error) {
	stdout := &proc.CappedBuffer{Limit: limit}
	if err := streamHardenedGit(ctx, repoDir, env, nil, stdout, args...); err != nil {
		return nil, err
	}
	if stdout.Overflowed() {
		return nil, fmt.Errorf("git %s printed more than %d bytes", args[0], limit)
	}
	return stdout.Bytes(), nil
}

// streamHardenedGit runs one hardened git command between stdin and stdout. On
// error, stdout may have received part of the output, and a command abandoned at
// the deadline may still be writing to it.
func streamHardenedGit(ctx context.Context, repoDir string, env []string, stdin io.Reader, stdout io.Writer, args ...string) error {
	hardened := append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
		"-c", "core.quotePath=false",
	}, args...)
	cmd, err := proc.CommandOutside(ctx, "git", repoDir, env, hardened...)
	if err != nil {
		return fmt.Errorf("git %s failed: %w", args[0], err)
	}
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Stdin = stdin
	cmd.Stdout = stdout
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return fmt.Errorf("git %s did not finish within the run's deadline", args[0])
	}
	if err != nil {
		return fmt.Errorf("git %s failed: %w", args[0], err)
	}
	return nil
}

// streamGitDiff writes the hardened binary diff between two commits to w.
func streamGitDiff(ctx context.Context, repoDir string, env []string, w io.Writer, baseSHA, headSHA string) error {
	return streamHardenedGit(ctx, repoDir, env, nil, w, "diff", "--no-ext-diff", "--no-textconv", "--binary", baseSHA, headSHA)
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
	planHasConflicts := mergeQueuePlanHasConflicts(report.MergeQueuePlan, headSHA)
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
	case planHasConflicts && len(report.MergeQueuePlan.BaseConflicts) > 0:
		title = fmt.Sprintf("DevCouncil PR Dedup: merge-queue conflict(s) detected (%d pair(s), %d target(s) against the base; failing closed)%s", len(report.MergeQueuePlan.ConflictMatrix), len(report.MergeQueuePlan.BaseConflicts), planMeta)
	case planHasConflicts:
		title = fmt.Sprintf("DevCouncil PR Dedup: merge-queue semantic conflict(s) detected (%d pair(s); failing closed)%s", len(report.MergeQueuePlan.ConflictMatrix), planMeta)
	case len(report.Overlaps) > 0:
		title = fmt.Sprintf("DevCouncil PR Dedup: clean merge (%d sibling PR(s) edit overlapping paths)%s", len(report.Overlaps), planMeta)
	default:
		title = fmt.Sprintf("DevCouncil PR Dedup: clean (%d of %d open sibling PR(s) compared)%s", report.FetchedSiblings, report.InspectedSiblings, planMeta)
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
		b.WriteString("| Sibling PR | Duplicate Patch | AST Similarity | 3-Way Conflict | Paths |\n| --- | --- | --- | --- | --- |\n")
		for _, ov := range report.Overlaps {
			dupStr := "no"
			if ov.DuplicatePatch {
				dupStr = "yes"
			}
			astStr := "-"
			switch {
			case ov.Type1ASTDuplicate:
				astStr = fmt.Sprintf("type1_exact (%.2f)", ov.SimilarityScore)
			case ov.Type2StructuralMatch:
				astStr = fmt.Sprintf("type2_structural (%.2f, advisory)", ov.SimilarityScore)
			case ov.Type3NearClone:
				astStr = fmt.Sprintf("type3_near_clone (%.2f, advisory)", ov.SimilarityScore)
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
			fmt.Fprintf(&b, "| #%d | %s | %s | %s | %s |\n", ov.Number, dupStr, astStr, confStr, pathCell)
		}
	}

	if isDegraded {
		b.WriteString("\n#### Degraded Checks (Failing Closed)\n\n")
		for _, code := range report.Degraded {
			fmt.Fprintf(&b, "- `%s`: pre-CI deduplication check could not complete cleanly.\n", sanitizeCode(code))
		}
	}

	var notes []string
	for _, ov := range report.Overlaps {
		if ov.PatchIDOnlyMatch {
			notes = append(notes, fmt.Sprintf("- Sibling PR #%d has the same patch-id but was not confirmed as the same change; patch-id ignores whitespace and position.\n", ov.Number))
		}
	}
	for _, code := range report.Advisory {
		notes = append(notes, fmt.Sprintf("- `%s`: optional AST duplicate comparison did not run.\n", sanitizeCode(code)))
	}
	if len(notes) > 0 {
		b.WriteString("\n#### Advisory Notes (Not Blocking)\n\n")
		b.WriteString(strings.Join(notes, ""))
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
	// The check run is public text, and the plan spells the files it found.
	plan = prgate.RedactMergeQueuePlan(plan)
	formatTarget := func(t string) string { return formatMergeQueueTarget(t, labels) }
	b.WriteString("\n#### DevMap Merge Queue Plan\n\n")
	fmt.Fprintf(b, "- **Planner status:** `%s` (verified: `%t`)\n", sanitizeCode(plan.Status), plan.Verified)
	if plan.Truncated {
		b.WriteString("- **Truncated:** `true` (bounded by sibling/target cap or wall-clock budget)\n")
	}
	if plan.DegradedReason != "" {
		fmt.Fprintf(b, "- **Fallback:** %s\n", sanitizeCode(plan.DegradedReason))
	}
	if !plan.Verified || plan.Status == "degraded" {
		prgate.WriteMergeQueueUnverified(b, plan.UnverifiedTargets, formatTarget)
		b.WriteString("- **Remediation:** Failing closed because the DevMap merge-queue plan is unverified or degraded. Rebuild the DevMap CSR index with `devmap build` and re-run checks.\n")
		return
	}

	if len(plan.Targets) > 0 {
		b.WriteString("\n**Recommended Merge Order (Lowest Risk First)**\n\n")
		b.WriteString("| Rank | Target | Risk | Tier | Blast Radius | Conflicts | Batch |\n| --- | --- | --- | --- | --- | --- | --- |\n")
		for _, t := range plan.Targets {
			batch := t.Exclusion()
			if batch == "" {
				batch = fmt.Sprintf("Batch %d", t.BatchIndex+1)
			}
			fmt.Fprintf(
				b,
				"| %d | `%s` | %d | `%s` | %d | %d | %s |\n",
				t.Rank,
				formatTarget(t.Target),
				t.RiskScore,
				sanitizeCode(t.RiskTier),
				t.BlastRadius,
				t.ConflictDegree,
				batch,
			)
		}
	}
	prgate.WriteMergeQueueBaseConflicts(b, plan.BaseConflicts, formatTarget)

	if len(plan.ConflictMatrix) > 0 {
		b.WriteString("\n**Semantic Conflict Matrix**\n\n")
		b.WriteString("| Pair | Relation | Direct | Add/Add | 1-Hop | Merge-Tree |\n| --- | --- | --- | --- | --- | --- |\n")
		hasMergeTreeEdge := false
		for _, edge := range plan.ConflictMatrix {
			mtCell := "no"
			if edge.GitMergeTreeConflict {
				hasMergeTreeEdge = true
				if len(edge.MergeTreePaths) > 0 {
					var escaped []string
					for i, p := range edge.MergeTreePaths {
						if i >= 5 {
							escaped = append(escaped, fmt.Sprintf("(+%d more)", len(edge.MergeTreePaths)-i))
							break
						}
						escaped = append(escaped, prgate.EscapeMarkdownPath(p))
					}
					mtCell = "yes (" + strings.Join(escaped, ", ") + ")"
				} else {
					mtCell = "yes"
				}
			}
			fmt.Fprintf(
				b,
				"| `%s` <-> `%s` | `%s` | %d | %d | %d | %s |\n",
				formatMergeQueueTarget(edge.TargetA, labels),
				formatMergeQueueTarget(edge.TargetB, labels),
				sanitizeCode(edge.Relation),
				edge.DirectSymbolOverlap,
				edge.PathAddAddCollisions,
				edge.CallerCalleeLinks,
				mtCell,
			)
		}
		if hasMergeTreeEdge {
			b.WriteString("\n_Note: External `git merge-tree` conflicts reflect 1-by-N target-vs-sibling checks from Stage 1; sibling-vs-sibling textual conflicts require N-by-N `git merge-tree` checks._\n")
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
