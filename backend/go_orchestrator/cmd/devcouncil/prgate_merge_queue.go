package main

import (
	"context"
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

const maxStandaloneSiblings = 31 // 1 target + up to 31 siblings = 32 max merge-queue targets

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

func runStandaloneMergeTree(
	ctx context.Context,
	repoDir string,
	git *proc.GitSession,
	headSHA string,
	siblings []string,
	runMergeTree bool,
) (*prgate.MergeTreeSummary, []devmap.ExternalConflictPair, []resolvedSiblingRef) {
	var summary *prgate.MergeTreeSummary
	if runMergeTree {
		summary = &prgate.MergeTreeSummary{
			Scope: "target_vs_siblings",
		}
	}
	var externalConflicts []devmap.ExternalConflictPair
	var resolved []resolvedSiblingRef
	seenSHA := map[string]struct{}{headSHA: {}}

	for _, rawRef := range siblings {
		if len(resolved) >= maxStandaloneSiblings {
			break
		}
		sibSHA, err := gitrev.ResolveRevSession(ctx, git, rawRef)
		if err != nil {
			if summary != nil {
				summary.SiblingsChecked++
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

		summary.SiblingsChecked++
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

	return summary, externalConflicts, resolved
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
