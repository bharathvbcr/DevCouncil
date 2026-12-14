package prgate

import (
	"context"
	"fmt"
	"regexp"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// AnalysisMode constants identify how the PR Gate diff range was scoped.
const (
	AnalysisModeFull         = "full"
	AnalysisModeIncremental  = "incremental"
	AnalysisModeRangeDiff    = "range_diff"
	AnalysisModeFullFallback = "full_fallback"
)

// FallbackReason constants explain why an incremental run fell back to a full
// merge_base..head_sha evaluation.
const (
	FallbackLastReviewedUnreachable = "last_reviewed_unreachable"
	FallbackAncestryCheckFailed     = "ancestry_check_failed"
	FallbackRangeDiffBaseMissing    = "range_diff_base_unavailable"
	FallbackRangeDiffFailed         = "range_diff_failed"
	// FallbackRangeDiffMerges: either rewritten range contains a merge
	// commit, which `git range-diff` does not compare.
	FallbackRangeDiffMerges = "range_diff_merges"
	// FallbackMergeBaseMoved: the merge base differs from the one recorded
	// with the review of the last reviewed head, so commits between the two
	// may be part of the PR without being inside lastReviewed..head.
	FallbackMergeBaseMoved = "merge_base_moved"
	// FallbackLastMergeBaseUnknown: no merge base was recorded with the
	// review, so reusing the last reviewed head cannot be shown to be safe.
	FallbackLastMergeBaseUnknown = "last_merge_base_unknown"
)

// DiffScope captures the resolved commit range and incremental metadata for a
// PR Gate invocation.
type DiffScope struct {
	MergeBaseSHA    string
	DiffBaseSHA     string
	LastReviewedSHA string
	AnalysisMode    string
	FallbackReason  string
}

// rangeDiffHeaderRe matches commit summary lines emitted by `git range-diff`:
//
//	1:  abc1234 = 1:  def5678 subject
//	2:  abc1234 ! 2:  def5678 subject
//	-:  ------- > 3:  9876543 subject
//	2:  abc1234 < -:  ------- subject
//
// The new revision ends at whitespace or end of line rather than a word
// boundary so the all-dash placeholder of a dropped (`<`) entry still parses.
var rangeDiffHeaderRe = regexp.MustCompile(`^\s*(?:\d+|-):\s+[0-9a-f-]+\s+([=!<>])\s+(?:\d+|-):\s+([0-9a-f-]+)(?:\s|$)`)

// rangeDiffEntryStartRe matches any line shaped like the start of a commit
// summary entry; one that rangeDiffHeaderRe cannot parse is unclassified.
var rangeDiffEntryStartRe = regexp.MustCompile(`^\s*(?:\d+|-):\s`)

// ResolveDiffScope determines the commit range to verify for baseSHA..headSHA,
// taking an optional lastReviewedSHA, and lastMergeBaseSHA (the merge base
// recorded with the review of lastReviewedSHA), into account:
//
//   - When lastReviewedSHA is empty, uses full merge_base..headSHA.
//   - When lastReviewedSHA equals headSHA or is a reachable ancestor of it
//     (fast-forward push), scopes to lastReviewedSHA..headSHA, but only when
//     lastMergeBaseSHA is the current merge base. A missing or different
//     recorded merge base (for example after a retarget to an older branch)
//     falls back to merge_base..headSHA.
//   - When lastReviewedSHA is reachable but NOT an ancestor of headSHA
//     (rebase / force-push), falls back to merge_base..headSHA when the
//     recorded merge base is missing or differs, and otherwise runs guarded
//     `git range-diff` between
//     old_merge_base..lastReviewedSHA and merge_base..headSHA. If a leading
//     prefix of rewritten commits is identical (`=`) and no commits were
//     dropped (`<`), narrows DiffBaseSHA to the last unchanged commit in the
//     new series; otherwise evaluates merge_base..headSHA safely without ever
//     reporting a false pass. If either range contains a merge commit
//     (which range-diff does not compare), falls back to merge_base..headSHA.
//   - When lastReviewedSHA is missing/unreachable or range-diff fails, falls
//     back safely to full merge_base..headSHA.
//   - Fails closed (returns an error) if merge-base(baseSHA, headSHA) itself
//     cannot be computed.
func ResolveDiffScope(ctx context.Context, git *proc.GitSession, baseSHA, headSHA, lastReviewedSHA, lastMergeBaseSHA string) (DiffScope, error) {
	mergeBaseSHA, err := gitrev.MergeBaseSession(ctx, git, baseSHA, headSHA)
	if err != nil {
		return DiffScope{}, fmt.Errorf("merge-base(%s, %s): %w", baseSHA, headSHA, err)
	}

	if lastReviewedSHA == "" {
		return DiffScope{
			MergeBaseSHA: mergeBaseSHA,
			DiffBaseSHA:  mergeBaseSHA,
			AnalysisMode: AnalysisModeFull,
		}, nil
	}

	// Reusing the approved head as the diff base is safe only while the merge
	// base recorded with that review is still the merge base.
	mergeBaseFallback := ""
	switch {
	case lastMergeBaseSHA == "":
		mergeBaseFallback = FallbackLastMergeBaseUnknown
	case lastMergeBaseSHA != mergeBaseSHA:
		mergeBaseFallback = FallbackMergeBaseMoved
	}

	if lastReviewedSHA == headSHA {
		if mergeBaseFallback != "" {
			return DiffScope{
				MergeBaseSHA:    mergeBaseSHA,
				DiffBaseSHA:     mergeBaseSHA,
				LastReviewedSHA: lastReviewedSHA,
				AnalysisMode:    AnalysisModeFullFallback,
				FallbackReason:  mergeBaseFallback,
			}, nil
		}
		return DiffScope{
			MergeBaseSHA:    mergeBaseSHA,
			DiffBaseSHA:     lastReviewedSHA,
			LastReviewedSHA: lastReviewedSHA,
			AnalysisMode:    AnalysisModeIncremental,
		}, nil
	}

	// Verify lastReviewedSHA is present as a commit object in the repository.
	if _, err := gitrev.ResolveRevSession(ctx, git, lastReviewedSHA); err != nil {
		return DiffScope{
			MergeBaseSHA:    mergeBaseSHA,
			DiffBaseSHA:     mergeBaseSHA,
			LastReviewedSHA: lastReviewedSHA,
			AnalysisMode:    AnalysisModeFullFallback,
			FallbackReason:  FallbackLastReviewedUnreachable,
		}, nil
	}

	isAnc, err := gitrev.IsAncestorSession(ctx, git, lastReviewedSHA, headSHA)
	if err != nil {
		return DiffScope{
			MergeBaseSHA:    mergeBaseSHA,
			DiffBaseSHA:     mergeBaseSHA,
			LastReviewedSHA: lastReviewedSHA,
			AnalysisMode:    AnalysisModeFullFallback,
			FallbackReason:  FallbackAncestryCheckFailed,
		}, nil
	}
	if isAnc {
		if mergeBaseFallback != "" {
			return DiffScope{
				MergeBaseSHA:    mergeBaseSHA,
				DiffBaseSHA:     mergeBaseSHA,
				LastReviewedSHA: lastReviewedSHA,
				AnalysisMode:    AnalysisModeFullFallback,
				FallbackReason:  mergeBaseFallback,
			}, nil
		}
		return DiffScope{
			MergeBaseSHA:    mergeBaseSHA,
			DiffBaseSHA:     lastReviewedSHA,
			LastReviewedSHA: lastReviewedSHA,
			AnalysisMode:    AnalysisModeIncremental,
		}, nil
	}

	// The old merge base below is recomputed from the current base, so after a
	// retarget to an older branch it matches the current merge base and the
	// drift check in selectRangeDiffBase cannot see the move. Narrowing past
	// an `=` prefix needs the recorded merge base to hold here too.
	if mergeBaseFallback != "" {
		return DiffScope{
			MergeBaseSHA:    mergeBaseSHA,
			DiffBaseSHA:     mergeBaseSHA,
			LastReviewedSHA: lastReviewedSHA,
			AnalysisMode:    AnalysisModeFullFallback,
			FallbackReason:  mergeBaseFallback,
		}, nil
	}

	// Force-push / rebase path: compute old merge base and run guarded git range-diff.
	oldMergeBase, err := gitrev.MergeBaseSession(ctx, git, baseSHA, lastReviewedSHA)
	if err != nil {
		return DiffScope{
			MergeBaseSHA:    mergeBaseSHA,
			DiffBaseSHA:     mergeBaseSHA,
			LastReviewedSHA: lastReviewedSHA,
			AnalysisMode:    AnalysisModeFullFallback,
			FallbackReason:  FallbackRangeDiffBaseMissing,
		}, nil
	}

	rdOut, err := gitrev.RangeDiffSession(ctx, git, oldMergeBase+".."+lastReviewedSHA, mergeBaseSHA+".."+headSHA)
	if err != nil {
		return DiffScope{
			MergeBaseSHA:    mergeBaseSHA,
			DiffBaseSHA:     mergeBaseSHA,
			LastReviewedSHA: lastReviewedSHA,
			AnalysisMode:    AnalysisModeFullFallback,
			FallbackReason:  FallbackRangeDiffFailed,
		}, nil
	}

	// `git range-diff` ignores merge commits, so an all-`=` comparison says
	// nothing about tree changes a merge introduces. Only narrow linear ranges.
	for _, rng := range []string{oldMergeBase + ".." + lastReviewedSHA, mergeBaseSHA + ".." + headSHA} {
		hasMerges, mErr := rangeHasMerges(ctx, git, rng)
		if mErr != nil || hasMerges {
			reason := FallbackRangeDiffMerges
			if mErr != nil {
				reason = FallbackRangeDiffFailed
			}
			return DiffScope{
				MergeBaseSHA:    mergeBaseSHA,
				DiffBaseSHA:     mergeBaseSHA,
				LastReviewedSHA: lastReviewedSHA,
				AnalysisMode:    AnalysisModeFullFallback,
				FallbackReason:  reason,
			}, nil
		}
	}

	diffBase := selectRangeDiffBase(ctx, git, rdOut, oldMergeBase, mergeBaseSHA, headSHA)
	return DiffScope{
		MergeBaseSHA:    mergeBaseSHA,
		DiffBaseSHA:     diffBase,
		LastReviewedSHA: lastReviewedSHA,
		AnalysisMode:    AnalysisModeRangeDiff,
	}, nil
}

// rangeHasMerges reports whether the commit range rng (already validated as a
// strict <sha>..<sha> range by the range-diff call) contains a merge commit.
func rangeHasMerges(ctx context.Context, git *proc.GitSession, rng string) (bool, error) {
	out, err := gitrev.SessionRunner{Session: git}.Output(ctx, "", "git", "rev-list", "--merges", "--count", rng)
	if err != nil {
		return false, err
	}
	n, err := strconv.Atoi(strings.TrimSpace(string(out)))
	if err != nil {
		return false, fmt.Errorf("rev-list --merges --count: %w", err)
	}
	return n > 0, nil
}

// selectRangeDiffBase parses `git range-diff` commit summary lines and returns
// the safest narrow base SHA in the new commit series. Any ambiguity, dropped
// commit, or base drift falls back to mergeBaseSHA so
// a force-push can never produce a false pass.
func selectRangeDiffBase(ctx context.Context, git *proc.GitSession, rangeDiffOutput, oldMergeBase, mergeBaseSHA, headSHA string) string {
	type rdEntry struct {
		op     string
		newRev string
	}
	var entries []rdEntry
	for _, line := range strings.Split(rangeDiffOutput, "\n") {
		m := rangeDiffHeaderRe.FindStringSubmatch(line)
		if len(m) != 3 {
			// An entry the parser cannot classify could be a dropped or
			// changed commit; never narrow the range past it.
			if rangeDiffEntryStartRe.MatchString(line) {
				return mergeBaseSHA
			}
			continue
		}
		entries = append(entries, rdEntry{op: m[1], newRev: m[2]})
	}
	if len(entries) == 0 {
		return mergeBaseSHA
	}

	// Any dropped commit (`<`) changes the net PR diff; evaluate full merge_base..head.
	for _, e := range entries {
		if e.op == "<" {
			return mergeBaseSHA
		}
	}

	// When the target base moved, even identical (`=`) commits were only
	// reviewed against the old base; re-verify mergeBaseSHA..headSHA.
	if oldMergeBase != mergeBaseSHA {
		return mergeBaseSHA
	}

	// Walk the leading prefix of identical (`=`) commits in the new series.
	var lastEqualNewRev string
	allEqual := true
	for _, e := range entries {
		if e.op == "=" {
			lastEqualNewRev = e.newRev
			continue
		}
		allEqual = false
		break
	}

	if allEqual {
		return headSHA
	}

	if lastEqualNewRev == "" || strings.HasPrefix(lastEqualNewRev, "-") {
		return mergeBaseSHA
	}
	resolved, err := gitrev.ResolveRevSession(ctx, git, lastEqualNewRev)
	if err != nil || !gitrev.IsSHA40(resolved) {
		return mergeBaseSHA
	}
	isAnc, err := gitrev.IsAncestorSession(ctx, git, resolved, headSHA)
	if err != nil || !isAnc {
		return mergeBaseSHA
	}
	return resolved
}
