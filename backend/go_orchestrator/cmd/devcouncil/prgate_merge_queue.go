package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// maxStandaloneSiblings caps the merge-queue plan only: 1 target + up to 31
// siblings = 32 max planner targets. merge-tree is pairwise and has no such limit.
const maxStandaloneSiblings = 31

type stringSliceFlag []string

func (s *stringSliceFlag) String() string {
	return strings.Join(*s, ",")
}

func (s *stringSliceFlag) Set(val string) error {
	trimmed := strings.TrimSpace(val)
	if trimmed == "" {
		return nil
	}
	*s = append(*s, trimmed)
	return nil
}

func parseSiblingRefs(rawList string, repeated []string) []string {
	var out []string
	seen := make(map[string]struct{})
	add := func(token string) {
		t := strings.TrimSpace(token)
		if t == "" {
			return
		}
		if _, dup := seen[t]; dup {
			return
		}
		seen[t] = struct{}{}
		out = append(out, t)
	}
	for _, field := range strings.FieldsFunc(rawList, func(r rune) bool {
		return r == ',' || r == '\n' || r == '\r'
	}) {
		add(field)
	}
	for _, r := range repeated {
		add(r)
	}
	return out
}

type resolvedSiblingRef struct {
	Ref     string
	HeadSHA string
}

// attachStandaloneSiblingChecks runs the opt-in sibling checks and records them
// on in. A sibling a requested check did not cover is always recorded as an
// error, never left out. The returned notice, if any, tells the author what was
// not compared, because the report's degraded entries carry fixed text only.
func attachStandaloneSiblingChecks(
	ctx context.Context,
	opts prGateEvalOptions,
	git *proc.GitSession,
	headSHA string,
	in *prgate.EvalInput,
) *prgate.NoticeItem {
	summary, conflicts, resolved, unresolved := runStandaloneMergeTree(ctx, opts.Root, git, headSHA, opts.Siblings, opts.MergeTree)
	if len(resolved) == 0 && unresolved == 0 {
		return noSiblingNotice()
	}
	in.MergeTree = summary
	if opts.MergeTree {
		in.MergeQueueExternalScope = "target_vs_siblings"
	}
	if !opts.MergeQueue {
		return nil
	}

	planned, plannedConflicts := capPlanSiblings(resolved, conflicts)
	var planErr error
	var notice *prgate.NoticeItem
	if len(planned) > 0 {
		devmapBin, err := resolvePRGateDevmap(opts.Root, opts.DevmapFlag)
		if err != nil {
			planErr = err
		} else {
			mqCtx, cancel := context.WithTimeout(ctx, opts.Timeout)
			defer cancel()
			// Plan against the base commit, not the merge base: head always
			// merges cleanly into its own ancestor.
			in.MergeQueuePlan, in.MergeQueueLabels, planErr = runStandaloneMergeQueuePlan(
				mqCtx, opts.Root, git, devmapBin, opts.BaseSHA, headSHA, planned, plannedConflicts, opts.Timeout)
		}
	}
	if unplanned := unresolved + len(resolved) - len(planned); unplanned > 0 {
		reason := fmt.Sprintf("%d requested sibling(s) not planned: %d unresolved, %d over the limit of %d",
			unplanned, unresolved, len(resolved)-len(planned), maxStandaloneSiblings)
		planErr = errors.Join(planErr, errors.New(reason))
		notice = &prgate.NoticeItem{
			Code:    "merge_queue_siblings_not_planned",
			Message: "The merge-queue plan is incomplete: " + reason + ".",
		}
		if in.MergeQueuePlan != nil {
			// The planner verified only the targets it was given.
			in.MergeQueuePlan.Verified = false
			if in.MergeQueuePlan.DegradedReason == "" {
				in.MergeQueuePlan.DegradedReason = reason
			}
		}
	}
	in.MergeQueueErr = planErr
	return notice
}

// capPlanSiblings returns the siblings that fit in one merge-queue plan, and
// the conflicts among those targets: a conflict may only name a planned target.
func capPlanSiblings(resolved []resolvedSiblingRef, conflicts []devmap.ExternalConflictPair) ([]resolvedSiblingRef, []devmap.ExternalConflictPair) {
	if len(resolved) <= maxStandaloneSiblings {
		return resolved, conflicts
	}
	planned := resolved[:maxStandaloneSiblings]
	inPlan := make(map[string]struct{}, len(planned))
	for _, s := range planned {
		inPlan[s.HeadSHA] = struct{}{}
	}
	var kept []devmap.ExternalConflictPair
	for _, c := range conflicts {
		if _, ok := inPlan[c.TargetB]; ok {
			kept = append(kept, c)
		}
	}
	return planned, kept
}

// noSiblingNotice says that a requested sibling check had nothing to compare. An
// empty queue is normal, so it does not degrade the gate, but the report must
// not look as if the check ran.
func noSiblingNotice() *prgate.NoticeItem {
	return &prgate.NoticeItem{
		Code:    "no_sibling_to_compare",
		Message: "Merge-tree or merge-queue checks were requested, but no sibling other than the PR head was given; they did not run.",
	}
}

// runStandaloneMergeTree resolves siblings and, with runMergeTree, checks each
// against headSHA. The last result counts siblings that did not resolve, so a
// caller without a summary can still tell they were dropped. A ref that names
// headSHA or an already seen commit is skipped, not failed.
func runStandaloneMergeTree(
	ctx context.Context,
	repoDir string,
	git *proc.GitSession,
	headSHA string,
	siblings []string,
	runMergeTree bool,
) (*prgate.MergeTreeSummary, []devmap.ExternalConflictPair, []resolvedSiblingRef, int) {
	var summary *prgate.MergeTreeSummary
	if runMergeTree {
		summary = &prgate.MergeTreeSummary{
			Scope: "target_vs_siblings",
		}
	}
	var externalConflicts []devmap.ExternalConflictPair
	var resolved []resolvedSiblingRef
	unresolved := 0
	seenSHA := map[string]struct{}{headSHA: {}}

	for _, rawRef := range siblings {
		sibSHA, err := gitrev.ResolveRevSession(ctx, git, rawRef)
		if err != nil {
			unresolved++
			if summary != nil {
				summary.Results = append(summary.Results, prgate.MergeTreeSiblingResult{
					Ref:   rawRef,
					Error: "resolve_failed",
				})
			}
			continue
		}
		if _, dup := seenSHA[sibSHA]; dup {
			continue
		}
		seenSHA[sibSHA] = struct{}{}
		resolved = append(resolved, resolvedSiblingRef{
			Ref:     rawRef,
			HeadSHA: sibSHA,
		})

		if !runMergeTree {
			continue
		}

		res := prgate.MergeTreeSiblingResult{
			Ref:     rawRef,
			HeadSHA: sibSHA,
		}
		commonBase, mbErr := gitrev.MergeBaseSession(ctx, git, headSHA, sibSHA)
		if mbErr != nil {
			res.Error = "merge_base_failed"
			summary.Results = append(summary.Results, res)
			continue
		}
		hasConflict, conflictPaths, mtErr := gitrev.MergeTreeCheck(ctx, repoDir, nil, commonBase, headSHA, sibSHA)
		if mtErr != nil {
			res.Error = "merge_tree_failed"
			summary.Results = append(summary.Results, res)
			continue
		}
		summary.SiblingsChecked++
		if hasConflict {
			res.HasConflict = true
			res.ConflictPaths = conflictPaths
			summary.ConflictCount++
			externalConflicts = append(externalConflicts, devmap.ExternalConflictPair{
				TargetA: headSHA,
				TargetB: sibSHA,
				Source:  "git_merge_tree",
				Paths:   append([]string(nil), conflictPaths...),
			})
		}
		summary.Results = append(summary.Results, res)
	}

	return summary, externalConflicts, resolved, unresolved
}

func runStandaloneMergeQueuePlan(
	ctx context.Context,
	repoDir string,
	git *proc.GitSession,
	devmapBin string,
	baseSHA string,
	headSHA string,
	siblings []resolvedSiblingRef,
	externalConflicts []devmap.ExternalConflictPair,
	timeout time.Duration,
) (*devmap.MergeQueuePlanReport, map[string]string, error) {
	if len(siblings) == 0 {
		return nil, nil, nil
	}

	labels := make(map[string]string, 1+len(siblings))
	targets := make([]string, 0, 1+len(siblings))
	labels[headSHA] = "HEAD"
	targets = append(targets, headSHA)
	for _, s := range siblings {
		labels[s.HeadSHA] = s.Ref
		targets = append(targets, s.HeadSHA)
	}

	// Create an isolated detached worktree at baseSHA strictly outside repoDir
	// so `devmap build` and `devmap merge-queue-plan` run against a base-indexed
	// store without mutating the user's checkout or its head-indexed store.
	tmpDir, err := os.MkdirTemp("", "devcouncil-mq-base-*")
	if err != nil {
		return nil, labels, fmt.Errorf("create merge-queue temp dir: %w", err)
	}
	if _, err := ensureOutsideDirs(tmpDir, []string{repoDir}); err != nil {
		_ = os.RemoveAll(tmpDir)
		return nil, labels, err
	}
	baseWorktree := filepath.Join(tmpDir, "base")
	defer func() {
		// Best-effort worktree unregister + directory removal.
		cleanCtx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		_, _ = git.Run(cleanCtx, 64<<10, "worktree", "remove", "--force", baseWorktree)
		_ = os.RemoveAll(tmpDir)
	}()

	if res, err := git.Run(ctx, 64<<10, "worktree", "add", "--detach", "--force", baseWorktree, baseSHA); err != nil || res.ExitCode != 0 {
		if err != nil {
			return nil, labels, fmt.Errorf("git worktree add base: %w", err)
		}
		return nil, labels, fmt.Errorf("git worktree add base exited %d", res.ExitCode)
	}

	client := devmap.New(devmapBin, baseWorktree)
	if timeout <= 0 {
		timeout = 2 * time.Minute
	}
	client.Timeout = timeout
	defer client.Close()

	if _, err := client.Build(ctx, timeout); err != nil {
		return nil, labels, fmt.Errorf("merge-queue base devmap build: %w", err)
	}

	plan, err := client.MergeQueuePlan(ctx, targets, devmap.MergeQueuePlanOptions{
		BaseRef:           baseSHA,
		MaxTargets:        len(targets),
		ExternalConflicts: externalConflicts,
	})
	if err != nil {
		return nil, labels, fmt.Errorf("devmap merge-queue-plan: %w", err)
	}
	return plan, labels, nil
}
