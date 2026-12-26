package repocache

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

var (
	// ErrMergeBaseUnverified reports a merge base that git found in a shallow
	// history but that commits beyond the shallow boundary could supersede. A
	// diff against it can omit files the head changed.
	ErrMergeBaseUnverified = errors.New("merge base is not confirmed by the fetched history")
	// ErrDepthLimit reports that a merge base was still missing or unverified
	// when the shallow fetch depth limit was reached.
	ErrDepthLimit = errors.New("shallow fetch depth limit reached")
	// ErrHistoryFetch reports that fetching or recording history failed, as
	// opposed to the fetched history having no usable merge base.
	ErrHistoryFetch = errors.New("fetch git history")
)

const (
	// publishTimeout bounds recording the boundary of a completed fetch. It runs
	// even when the job's own deadline has just passed.
	publishTimeout = 30 * time.Second
	// shallowLockWait bounds waiting for git's own lock on the shallow file,
	// which a background gc holds for moments.
	shallowLockWait = 5 * time.Second
)

// RevPair names two commits whose merge base a job needs.
type RevPair struct{ A, B string }

// History extends the bounded history held in one git directory until merge
// bases are certain. Callers serialize EnsureMergeBases per GitDir.
//
// Worktrees of a warm mirror share its `shallow` file, and `git fetch --depth`
// cuts that boundary again at commits whose parents are already present. So
// each fetch runs in a scratch git directory writing to the same object store,
// and only boundary commits whose parents are really absent are published. The
// history a running job can see therefore never shrinks.
type History struct {
	// GitDir is the bare mirror, or the .git directory of a checkout.
	GitDir string
	// ScratchDir is a path reserved for this GitDir's fetches, outside it.
	ScratchDir string
	RemoteURL  string
	FetchEnv   []string // may carry GIT_ASKPASS
	NoAuthEnv  []string

	InitialDepth      int
	MaxDepth          int
	MaxDeepenAttempts int

	// Maintain lets git repack GitDir after a fetch. Set it for long-lived mirrors.
	Maintain bool
}

// EnsureMergeBases fetches missing commits of pairs at InitialDepth, then
// deepens until the merge base of every pair is verified (VerifiedMergeBase) or
// a limit is reached, in which case it fails.
func (h *History) EnsureMergeBases(ctx context.Context, pairs ...RevPair) error {
	// A fetch that failed or was killed may have stored commits without
	// publishing where they are cut.
	if _, err := os.Stat(h.ScratchDir); err == nil {
		if err := h.publishBoundary(ctx); err != nil {
			return err
		}
	}

	var missing []string
	for _, rev := range pairRevs(pairs) {
		if !commitExists(ctx, h.GitDir, h.NoAuthEnv, rev) {
			missing = append(missing, rev)
		}
	}
	if len(missing) > 0 {
		if err := h.fetch(ctx, fmt.Sprintf("--depth=%d", h.InitialDepth), missing); err != nil {
			return err
		}
	}

	fetchedDepth := h.InitialDepth
	step := h.InitialDepth
	for attempt := 0; ; attempt++ {
		var (
			unresolved []RevPair
			lastErr    error
		)
		for _, p := range pairs {
			if _, err := VerifiedMergeBase(ctx, h.GitDir, h.NoAuthEnv, p.A, p.B); err != nil {
				unresolved = append(unresolved, p)
				lastErr = err
			}
		}
		if len(unresolved) == 0 {
			return nil
		}
		if ctx.Err() != nil {
			return lastErr
		}
		if _, err := os.Stat(filepath.Join(h.GitDir, "shallow")); err != nil {
			if errors.Is(err, os.ErrNotExist) {
				return fmt.Errorf("git merge-base failed after fetching full reachable history (unrelated histories): %w", lastErr)
			}
			return fmt.Errorf("stat shallow marker: %w", err)
		}
		if attempt >= h.MaxDeepenAttempts || fetchedDepth >= h.MaxDepth {
			if errors.Is(lastErr, ErrMergeBaseUnverified) {
				return fmt.Errorf("%w: history deeper than the shallow fetch depth limit (%d) could hold a newer merge base, so the changed files are unknown; merge the latest base commit into the head, or rebase the head onto it, and retry: %w", ErrDepthLimit, fetchedDepth, lastErr)
			}
			return fmt.Errorf("%w: git merge-base did not resolve within shallow fetch depth limit (%d): %w", ErrDepthLimit, fetchedDepth, lastErr)
		}
		step = min(step, h.MaxDepth-fetchedDepth)
		if err := h.fetch(ctx, fmt.Sprintf("--deepen=%d", step), pairRevs(unresolved)); err != nil {
			return err
		}
		fetchedDepth += step
		step *= 2
	}
}

// VerifiedMergeBase returns the merge base of a and b, or an error wrapping
// ErrMergeBaseUnverified when gitDir is shallow and the history it cut off
// could contain a better one.
//
// Any common ancestor hidden by the cut that is not an ancestor of the visible
// merge base is reached from a or b through a boundary commit that is not an
// ancestor of that merge base either. No such boundary commit means the visible
// answer is the one full history gives.
func VerifiedMergeBase(ctx context.Context, gitDir string, env []string, a, b string) (string, error) {
	if !gitrev.IsSHA40(a) || !gitrev.IsSHA40(b) {
		return "", errors.New("merge base requires 40-hex commits")
	}
	mb, err := RunHardenedGit(ctx, gitDir, env, "merge-base", a, b)
	if err != nil {
		return "", err
	}
	if !gitrev.IsSHA40(mb) {
		return "", fmt.Errorf("git merge-base returned invalid commit SHA %q", mb)
	}
	// One commit is an ancestor of the other, so no hidden commit can be better.
	if mb == a || mb == b {
		return mb, nil
	}
	boundary, err := readShallow(filepath.Join(gitDir, "shallow"))
	if err != nil {
		return "", err
	}
	if len(boundary) == 0 {
		return mb, nil
	}
	found := &boundaryScanner{boundary: boundary}
	if err := runGitIO(ctx, gitDir, env, nil, found, "rev-list", a, b, "--not", mb); err != nil {
		return "", err
	}
	if found.hit != "" {
		return "", fmt.Errorf("%w: git found %s, but history is cut at %s", ErrMergeBaseUnverified, mb, found.hit)
	}
	return mb, nil
}

// boundaryScanner reads rev-list output and remembers the first commit listed
// in boundary, without holding the output.
type boundaryScanner struct {
	boundary map[string]struct{}
	line     []byte
	hit      string
}

func (s *boundaryScanner) Write(p []byte) (int, error) {
	for rest := p; len(rest) > 0; {
		i := bytes.IndexByte(rest, '\n')
		if i < 0 {
			s.line = append(s.line, rest...)
			break
		}
		s.line = append(s.line, rest[:i]...)
		if _, ok := s.boundary[string(s.line)]; ok && s.hit == "" {
			s.hit = string(s.line)
		}
		s.line = s.line[:0]
		rest = rest[i+1:]
	}
	return len(p), nil
}

// fetch downloads refs into GitDir's object store through ScratchDir, then
// publishes the resulting boundary.
func (h *History) fetch(ctx context.Context, depthFlag string, refs []string) error {
	if err := ForceRemoveAll(h.ScratchDir); err != nil {
		return fmt.Errorf("%w: %w", ErrHistoryFetch, err)
	}
	if err := os.MkdirAll(h.ScratchDir, 0o700); err != nil {
		return fmt.Errorf("%w: %w", ErrHistoryFetch, err)
	}
	if _, err := RunHardenedGit(ctx, h.ScratchDir, h.NoAuthEnv, "init", "--bare", "--quiet"); err != nil {
		return fmt.Errorf("%w: %w", ErrHistoryFetch, err)
	}
	// Deepening is relative to the boundary the mirror already has.
	boundary, err := os.ReadFile(filepath.Join(h.GitDir, "shallow"))
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return fmt.Errorf("%w: %w", ErrHistoryFetch, err)
	}
	if len(boundary) > 0 {
		if err := os.WriteFile(filepath.Join(h.ScratchDir, "shallow"), boundary, 0o600); err != nil {
			return fmt.Errorf("%w: %w", ErrHistoryFetch, err)
		}
	}

	env := append(append([]string(nil), h.FetchEnv...), "GIT_OBJECT_DIRECTORY="+filepath.Join(h.GitDir, "objects"))
	// Git unpacks a small fetch object by object, so a dropped connection would
	// leave commits in the mirror with no record of where they are cut. A pack is
	// stored whole or not at all.
	if _, err := RunHardenedGit(ctx, h.ScratchDir, h.NoAuthEnv, "config", "fetch.unpackLimit", "1"); err != nil {
		return fmt.Errorf("%w: %w", ErrHistoryFetch, err)
	}
	// The scratch directory does not know the mirror's worktrees, so maintenance
	// started from it would treat their commits as garbage.
	args := append([]string{"fetch", "--no-auto-gc", "--no-tags", depthFlag, h.RemoteURL}, refs...)
	if _, err := RunHardenedGit(ctx, h.ScratchDir, env, args...); err != nil {
		// ScratchDir stays: a killed git may still be exiting, so the next
		// EnsureMergeBases accounts for whatever it stored.
		return fmt.Errorf("%w: %w", ErrHistoryFetch, err)
	}
	if err := h.publishBoundary(ctx); err != nil {
		return err
	}
	if h.Maintain {
		// Repack only. No ref names a mirror's commits, so past git's grace
		// period a prune would delete them and their boundary entries from under
		// running jobs. Eviction bounds the disk instead.
		_, _ = RunHardenedGit(ctx, h.GitDir, h.NoAuthEnv, "gc", "--auto", "--no-prune", "--quiet")
	}
	return nil
}

// publishBoundary merges ScratchDir's boundary into GitDir's in one rename and
// removes ScratchDir. On failure ScratchDir stays, for a later call to finish.
func (h *History) publishBoundary(ctx context.Context) (err error) {
	ctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), publishTimeout)
	defer cancel()
	defer func() {
		if err != nil {
			err = fmt.Errorf("%w: record shallow boundary: %w", ErrHistoryFetch, err)
		}
	}()

	shallowPath := filepath.Join(h.GitDir, "shallow")
	lockPath := shallowPath + ".lock"
	lock, err := createShallowLock(ctx, lockPath)
	if err != nil {
		return err
	}
	defer func() {
		_ = lock.Close()
		if err != nil {
			_ = os.Remove(lockPath)
		}
	}()

	candidates, err := readShallow(shallowPath)
	if err != nil {
		return err
	}
	// git writes the new boundary to shallow.lock before it downloads objects,
	// so a killed fetch leaves it there. Entries without objects are ignored.
	for _, name := range []string{"shallow", "shallow.lock"} {
		data, err := os.ReadFile(filepath.Join(h.ScratchDir, name))
		if err != nil && !errors.Is(err, os.ErrNotExist) {
			return err
		}
		for _, sha := range strings.Fields(string(data)) {
			if gitrev.IsSHA40(sha) {
				candidates[sha] = struct{}{}
			}
		}
	}
	boundary, err := h.incompleteCommits(ctx, candidates)
	if err != nil {
		return err
	}
	if len(boundary) == 0 {
		if err := os.Remove(shallowPath); err != nil && !errors.Is(err, os.ErrNotExist) {
			return err
		}
		_ = lock.Close()
		if err := os.Remove(lockPath); err != nil {
			return err
		}
		return ForceRemoveAll(h.ScratchDir)
	}
	if _, err := io.WriteString(lock, strings.Join(boundary, "\n")+"\n"); err != nil {
		return err
	}
	if err := lock.Close(); err != nil {
		return err
	}
	if err := os.Rename(lockPath, shallowPath); err != nil {
		return err
	}
	return ForceRemoveAll(h.ScratchDir)
}

// incompleteCommits returns the candidates, sorted, that have a parent absent
// from GitDir. Those are exactly the commits git must treat as shallow: every
// other stored commit arrived together with its parents.
func (h *History) incompleteCommits(ctx context.Context, candidates map[string]struct{}) ([]string, error) {
	if len(candidates) == 0 {
		return nil, nil
	}
	var in, raw bytes.Buffer
	for sha := range candidates {
		in.WriteString(sha + "\n")
	}
	// cat-file prints the stored commit, so parents are listed even where the
	// current boundary hides them.
	if err := runGitIO(ctx, h.GitDir, h.NoAuthEnv, &in, &raw, "cat-file", "--batch"); err != nil {
		return nil, err
	}
	parents := make(map[string][]string, len(candidates))
	r := bufio.NewReader(&raw)
	for range candidates {
		header, err := r.ReadString('\n')
		if err != nil {
			return nil, fmt.Errorf("read cat-file header: %w", err)
		}
		var sha, kind string
		var size int
		if _, err := fmt.Sscanf(header, "%s %s %d", &sha, &kind, &size); err != nil {
			if strings.HasSuffix(header, " missing\n") {
				continue // no such commit here, so nothing to cut
			}
			return nil, fmt.Errorf("unexpected cat-file header %q", header)
		}
		body := make([]byte, size+1)
		if _, err := io.ReadFull(r, body); err != nil {
			return nil, fmt.Errorf("read commit %s: %w", sha, err)
		}
		if kind != "commit" {
			return nil, fmt.Errorf("shallow entry %s is a %s", sha, kind)
		}
		head, _, _ := strings.Cut(string(body), "\n\n")
		for _, line := range strings.Split(head, "\n") {
			if p, ok := strings.CutPrefix(line, "parent "); ok {
				parents[sha] = append(parents[sha], p)
			}
		}
	}

	in.Reset()
	for _, ps := range parents {
		for _, p := range ps {
			in.WriteString(p + "\n")
		}
	}
	absent := make(map[string]struct{})
	if in.Len() > 0 {
		var out bytes.Buffer
		if err := runGitIO(ctx, h.GitDir, h.NoAuthEnv, &in, &out, "cat-file", "--batch-check=%(objectname)"); err != nil {
			return nil, err
		}
		for _, line := range strings.Split(out.String(), "\n") {
			if sha, ok := strings.CutSuffix(line, " missing"); ok {
				absent[sha] = struct{}{}
			}
		}
	}
	var out []string
	for sha, ps := range parents {
		for _, p := range ps {
			if _, ok := absent[p]; ok {
				out = append(out, sha)
				break
			}
		}
	}
	sort.Strings(out)
	return out, nil
}

// createShallowLock takes the lock git itself uses for the shallow file.
func createShallowLock(ctx context.Context, path string) (*os.File, error) {
	deadline := time.Now().Add(shallowLockWait)
	for {
		f, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
		if err == nil || !errors.Is(err, os.ErrExist) || time.Now().After(deadline) {
			return f, err
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-time.After(20 * time.Millisecond):
		}
	}
}

// readShallow returns the commits a shallow file lists; a missing file is empty.
func readShallow(path string) (map[string]struct{}, error) {
	data, err := os.ReadFile(path)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return nil, fmt.Errorf("read shallow boundary: %w", err)
	}
	out := make(map[string]struct{})
	for _, sha := range strings.Fields(string(data)) {
		if !gitrev.IsSHA40(sha) {
			return nil, fmt.Errorf("shallow boundary %s holds %q, not a commit", path, sha)
		}
		out[sha] = struct{}{}
	}
	return out, nil
}

func pairRevs(pairs []RevPair) []string {
	var out []string
	seen := make(map[string]struct{}, 2*len(pairs))
	for _, p := range pairs {
		for _, rev := range []string{p.A, p.B} {
			if _, ok := seen[rev]; !ok {
				seen[rev] = struct{}{}
				out = append(out, rev)
			}
		}
	}
	return out
}

// runGitIO runs one read-only git command with streamed stdin and stdout.
func runGitIO(ctx context.Context, dir string, env []string, stdin io.Reader, stdout io.Writer, args ...string) error {
	hardened := append([]string{"-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"}, args...)
	cmd, err := proc.CommandOutside(ctx, "git", dir, env, hardened...)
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
