package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// subprocessWaitDelay bounds how long a child's output pipes may stay open
// after it is killed at the deadline, so a grandchild holding them cannot keep
// the run alive (the group kill reaches it; this bounds the reap).
const subprocessWaitDelay = 5 * time.Second

// RunRequest carries the validated PR or merge_group parameters handed to a gate Runner.
type RunRequest struct {
	Owner        string
	Repo         string
	CloneURL     string
	InstallToken string
	BaseSHA      string
	HeadSHA      string
	BaseRef      string
	PullNumber   int
	Private      bool
	EventKind    string   // IndexKindPullRequest or IndexKindMergeGroup
	PeerHeadSHAs []string // active peer head SHAs to test via git merge-tree on merge_group
}

// MergeConflict records a textual merge conflict detected by `git merge-tree`.
type MergeConflict struct {
	PeerHeadSHA string
	Files       []string
}

// RunResult carries the `devcouncil pr-gate` report together with canonical
// patch-id, hashed DevMap symbol fingerprints, and merge-tree conflict results.
type RunResult struct {
	Report          prgate.Report
	PatchID         string
	EmptyDiff       bool
	ChangedFiles    []string
	HashedSymbolIDs []string
	SymbolFiles     map[string]string
	MergeConflicts  []MergeConflict
	AnalysisErr     error
}

// Runner executes `devcouncil pr-gate` against a pull request and returns the
// parsed `devcouncil.pr_gate/v1` report.
type Runner interface {
	Run(ctx context.Context, req RunRequest) (prgate.Report, error)
}

// ExtendedRunner is implemented by runners (including CLIRunner) that also
// compute canonical patch-ids, hashed DevMap symbol fingerprints, and
// merge-tree conflict checks inside the ephemeral workdir after auth purge.
type ExtendedRunner interface {
	RunExtended(ctx context.Context, req RunRequest) (RunResult, error)
}

// CLIRunner shallow-clones the PR head and base commits into an ephemeral
// temporary directory (treating the checkout strictly as untrusted data) and
// runs the pinned external `devcouncil pr-gate` binary.
type CLIRunner struct {
	DevCouncilBin string
	DevMapBin     string
	DCVerifyBin   string
	DCRedactBin   string
	BuildIndex    bool
	Timeout       time.Duration
}

// Run executes `devcouncil pr-gate` and returns the parsed report.
func (r *CLIRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	res, err := r.RunExtended(ctx, req)
	if err != nil {
		return prgate.Report{}, err
	}
	if res.AnalysisErr != nil {
		return prgate.Report{}, res.AnalysisErr
	}
	return res.Report, nil
}

// RunExtended performs an ephemeral shallow fetch of base, head, and (for
// merge_group) peer commits with hooks, fsmonitor, global/system gitconfig,
// and file:// protocol disabled, strict allowlisted subprocess environment,
// and credentials deleted immediately after `git fetch` — before `git checkout`,
// `git diff`, `git patch-id`, `git merge-tree`, `devcouncil pr-gate`, or
// `devmap blast` execute.
func (r *CLIRunner) RunExtended(ctx context.Context, req RunRequest) (RunResult, error) {
	if !gitrev.IsSHA40(req.BaseSHA) || !gitrev.IsSHA40(req.HeadSHA) {
		return RunResult{}, errors.New("invalid base or head commit SHA")
	}
	if strings.TrimSpace(r.DevCouncilBin) == "" {
		return RunResult{}, errors.New("devcouncil binary path is not configured")
	}
	if strings.TrimSpace(req.CloneURL) == "" {
		return RunResult{}, errors.New("repository clone URL is empty")
	}
	if !strings.HasPrefix(req.CloneURL, "https://") && !isLoopbackHTTP(req.CloneURL) {
		return RunResult{}, errors.New("refusing non-HTTPS repository clone URL")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	workDir, err := os.MkdirTemp("", "devcouncil-app-run-*")
	if err != nil {
		return RunResult{}, fmt.Errorf("create ephemeral workdir: %w", err)
	}
	defer os.RemoveAll(workDir)

	repoDir := filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")
	for _, d := range []string{repoDir, homeDir, tmpSubDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return RunResult{}, err
		}
	}

	// Build strict allowlist environment — never passes DEVCOUNCIL_WEBHOOK_SECRET,
	// DEVCOUNCIL_RELAY_TOKEN, private key paths, or ambient host credentials.
	baseEnv := allowlistedSubprocessEnv(homeDir, tmpSubDir)

	fetchEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)

	var askpassPath, tokenPath string
	if strings.TrimSpace(req.InstallToken) != "" {
		askpassPath = filepath.Join(workDir, "askpass.sh")
		tokenPath = filepath.Join(workDir, "token")
		if err := os.WriteFile(tokenPath, []byte(req.InstallToken), 0o600); err != nil {
			return RunResult{}, err
		}
		script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
		if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
			_ = os.Remove(tokenPath)
			return RunResult{}, err
		}
		fetchEnv = append(fetchEnv, "GIT_ASKPASS="+askpassPath)
	}
	purgeAuthFiles := func() {
		if tokenPath != "" {
			_ = os.Remove(tokenPath)
			tokenPath = ""
		}
		if askpassPath != "" {
			_ = os.Remove(askpassPath)
			askpassPath = ""
		}
	}
	defer purgeAuthFiles()

	gitRun := func(env []string, args ...string) (string, error) {
		stdout, err := runHardenedGit(runCtx, repoDir, env, nil, args...)
		if err != nil {
			return "", err
		}
		return strings.TrimSpace(string(stdout)), nil
	}

	peerSHAs := uniqueValidPeerSHAs(req.PeerHeadSHAs, req.BaseSHA, req.HeadSHA)

	if _, err := gitRun(fetchEnv, "init", "--quiet"); err != nil {
		return RunResult{}, err
	}
	if _, err := gitRun(fetchEnv, "remote", "add", "origin", req.CloneURL); err != nil {
		return RunResult{}, err
	}
	if _, err := gitRun(fetchEnv, "fetch", "--no-tags", "--depth=1", "origin", req.BaseSHA, req.HeadSHA); err != nil {
		return RunResult{}, err
	}
	if req.EventKind == IndexKindMergeGroup && len(peerSHAs) > 0 {
		fetchArgs := append([]string{"fetch", "--no-tags", "--depth=1", "origin"}, peerSHAs...)
		if _, err := gitRun(fetchEnv, fetchArgs...); err != nil {
			return RunResult{}, fmt.Errorf("fetch merge_group peer commits: %w", err)
		}
	}

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before checking out
	// untrusted tree data or running `git diff`, `git patch-id`, `git merge-tree`,
	// `devcouncil pr-gate`, or `devmap blast`.
	purgeAuthFiles()

	noAuthGitEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)
	if _, err := gitRun(noAuthGitEnv, "checkout", "--detach", "--force", req.HeadSHA); err != nil {
		return RunResult{}, err
	}
	actualHead, err := gitRun(noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil {
		return RunResult{}, err
	}
	if actualHead != req.HeadSHA {
		return RunResult{}, fmt.Errorf("checkout HEAD mismatch: got %s, expected %s", actualHead, req.HeadSHA)
	}

	// Ensure all pinned tool binaries live strictly outside the untrusted checkout.
	for _, bin := range []string{r.DevCouncilBin, r.DevMapBin, r.DCVerifyBin, r.DCRedactBin} {
		if bin == "" {
			continue
		}
		if err := ensurePathOutside(repoDir, bin); err != nil {
			return RunResult{}, err
		}
	}

	// Compute canonical patch-id and changed files strictly after auth purge.
	patchID, emptyDiff, err := computeCanonicalPatchID(runCtx, repoDir, noAuthGitEnv, req.BaseSHA, req.HeadSHA)
	if err != nil {
		return RunResult{}, fmt.Errorf("compute canonical patch-id: %w", err)
	}
	changedFiles, err := computeChangedFiles(runCtx, repoDir, noAuthGitEnv, req.BaseSHA, req.HeadSHA)
	if err != nil {
		return RunResult{}, fmt.Errorf("compute changed files: %w", err)
	}

	jsonOut := filepath.Join(workDir, "pr-gate.json")
	args := []string{
		"pr-gate",
		"--repo", repoDir,
		"--base", req.BaseSHA,
		"--head", req.HeadSHA,
		"--mode", "enforce",
		"--format", "json",
		"--json-out", jsonOut,
		fmt.Sprintf("--build-index=%t", r.BuildIndex),
		"--timeout", timeout.String(),
	}
	if r.DevMapBin != "" {
		args = append(args, "--devmap", r.DevMapBin)
	}
	if r.DCVerifyBin != "" {
		args = append(args, "--dcverify", r.DCVerifyBin)
	}
	if r.DCRedactBin != "" {
		args = append(args, "--dcredact", r.DCRedactBin)
	}

	cmd := exec.CommandContext(runCtx, r.DevCouncilBin, args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = workDir
	cmd.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
	// A run cut off at its deadline is not a verdict, whatever it left in
	// --json-out: the report may be one the killed process was still writing.
	if timedOut {
		return RunResult{}, fmt.Errorf("devcouncil pr-gate did not finish within %s", timeout)
	}

	// `devcouncil pr-gate` exits 1 on findings and 2 on degraded/error while
	// still emitting a valid JSON report to `--json-out`.
	reportBytes, readErr := os.ReadFile(jsonOut)
	if readErr != nil {
		if runErr != nil {
			return RunResult{}, fmt.Errorf("devcouncil pr-gate execution failed: %w", runErr)
		}
		return RunResult{}, fmt.Errorf("read pr-gate report: %w", readErr)
	}
	var report prgate.Report
	if err := json.Unmarshal(reportBytes, &report); err != nil {
		return RunResult{}, fmt.Errorf("decode pr-gate report: %w", err)
	}

	result := RunResult{
		Report:       report,
		PatchID:      patchID,
		EmptyDiff:    emptyDiff,
		ChangedFiles: changedFiles,
	}

	// Extract hashed DevMap Seeds and Impacted symbol fingerprints when devmap is configured.
	if strings.TrimSpace(r.DevMapBin) != "" {
		blast, blastErr := runDevMapBlast(runCtx, r.DevMapBin, repoDir, baseEnv, req.BaseSHA)
		if blastErr != nil {
			result.AnalysisErr = fmt.Errorf("devmap blast symbol extraction failed: %w", blastErr)
		} else {
			result.HashedSymbolIDs, result.SymbolFiles = ExtractHashedSymbols(blast)
		}
	}

	// For merge_group checks, simulate 3-way merge conflicts against active peer heads.
	if req.EventKind == IndexKindMergeGroup && len(peerSHAs) > 0 {
		for _, peerSHA := range peerSHAs {
			conflicted, files, mergeErr := simulateMergeConflicts(runCtx, repoDir, noAuthGitEnv, req.BaseSHA, req.HeadSHA, peerSHA)
			if mergeErr != nil {
				if result.AnalysisErr == nil {
					result.AnalysisErr = fmt.Errorf("merge-tree simulation failed: %w", mergeErr)
				}
				break
			}
			if conflicted {
				result.MergeConflicts = append(result.MergeConflicts, MergeConflict{
					PeerHeadSHA: peerSHA,
					Files:       files,
				})
			}
		}
	}

	return result, nil
}

func hardenedGitArgs(args ...string) []string {
	return append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
	}, args...)
}

func runHardenedGit(ctx context.Context, repoDir string, env []string, stdin []byte, args ...string) ([]byte, error) {
	cmd := exec.CommandContext(ctx, "git", hardenedGitArgs(args...)...)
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
		return nil, fmt.Errorf("git %s did not finish within the run's deadline", args[0])
	}
	if err != nil {
		return nil, fmt.Errorf("git %s failed: %w", args[0], err)
	}
	return stdout.Bytes(), nil
}

// computeCanonicalPatchID computes the canonical `git patch-id --stable` digest
// over `git diff --no-ext-diff --no-textconv --binary <base> <head>`, matching
// GitPulse-labs/src-tauri/src/github/orchestrate.rs.
func computeCanonicalPatchID(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) (string, bool, error) {
	diffBytes, err := runHardenedGit(ctx, repoDir, env, nil,
		"diff", "--no-ext-diff", "--no-textconv", "--binary", baseSHA, headSHA,
	)
	if err != nil {
		return "", false, err
	}
	if len(diffBytes) == 0 {
		return "", true, nil
	}
	outBytes, err := runHardenedGit(ctx, repoDir, env, diffBytes, "patch-id", "--stable")
	if err != nil {
		return "", false, err
	}
	fields := strings.Fields(string(outBytes))
	if len(fields) == 0 {
		return "", true, nil
	}
	return fields[0], false, nil
}

func computeChangedFiles(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) ([]string, error) {
	outBytes, err := runHardenedGit(ctx, repoDir, env, nil,
		"diff", "--no-ext-diff", "--no-textconv", "--name-only", baseSHA, headSHA,
	)
	if err != nil {
		return nil, err
	}
	seen := make(map[string]struct{})
	var files []string
	for _, line := range strings.Split(string(outBytes), "\n") {
		p := strings.TrimSpace(line)
		if p == "" {
			continue
		}
		if gitrev.CheckRepoPath(p) != nil {
			continue
		}
		if _, ok := seen[p]; ok {
			continue
		}
		seen[p] = struct{}{}
		files = append(files, p)
	}
	sort.Strings(files)
	return files, nil
}

// simulateMergeConflicts runs strictly local `git merge-tree --write-tree --no-messages`
// (with `--merge-base=<baseSHA>` when provided so shallow fetches work) to detect
// textual merge conflicts without touching the working tree or index.
func simulateMergeConflicts(ctx context.Context, repoDir string, env []string, baseSHA, headSHA, peerHeadSHA string) (bool, []string, error) {
	args := []string{"merge-tree", "--write-tree", "--no-messages"}
	if gitrev.IsSHA40(baseSHA) {
		args = append(args, "--merge-base="+baseSHA)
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
		return false, nil, errors.New("git merge-tree did not finish within the run's deadline")
	}
	if err == nil {
		return false, nil, nil
	}
	var exitErr *exec.ExitError
	if !errors.As(err, &exitErr) || exitErr.ExitCode() != 1 {
		return false, nil, fmt.Errorf("git merge-tree failed: %w", err)
	}

	// Exit status 1 indicates merge conflicts; parse conflicted file paths from stdout.
	lines := strings.Split(stdout.String(), "\n")
	seen := make(map[string]struct{})
	var files []string
	for i := 1; i < len(lines); i++ {
		_, path, ok := strings.Cut(lines[i], "\t")
		if !ok {
			continue
		}
		trimmed := strings.TrimSpace(path)
		if trimmed == "" || gitrev.CheckRepoPath(trimmed) != nil {
			continue
		}
		if _, dup := seen[trimmed]; dup {
			continue
		}
		seen[trimmed] = struct{}{}
		files = append(files, trimmed)
	}
	sort.Strings(files)
	return true, files, nil
}

func runDevMapBlast(ctx context.Context, devmapBin, repoDir string, baseEnv []string, baseSHA string) (*devmap.Blast, error) {
	if !gitrev.IsSHA40(baseSHA) {
		return nil, errors.New("invalid base SHA for devmap blast")
	}
	cmd := exec.CommandContext(ctx, devmapBin, "blast", "--since="+baseSHA, "--json")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = repoDir
	cmd.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return nil, errors.New("devmap blast did not finish within the run's deadline")
	}
	if err != nil {
		return nil, fmt.Errorf("devmap blast failed: %w", err)
	}
	return devmap.DecodeBlast(stdout.Bytes())
}

func uniqueValidPeerSHAs(peers []string, baseSHA, headSHA string) []string {
	seen := make(map[string]struct{}, len(peers))
	var out []string
	for _, sha := range peers {
		sha = strings.TrimSpace(sha)
		if !gitrev.IsSHA40(sha) || sha == headSHA || sha == baseSHA {
			continue
		}
		if _, ok := seen[sha]; ok {
			continue
		}
		seen[sha] = struct{}{}
		out = append(out, sha)
	}
	sort.Strings(out)
	return out
}

// allowlistedSubprocessEnv constructs a minimal, strict allowlist environment
// for git and `devcouncil pr-gate` children running against untrusted repos.
func allowlistedSubprocessEnv(homeDir, tmpDir string) []string {
	env := []string{
		"HOME=" + homeDir,
		"TMPDIR=" + tmpDir,
	}
	for _, key := range []string{"PATH", "LANG", "LC_ALL", "LC_CTYPE", "TZ"} {
		if v := os.Getenv(key); v != "" {
			env = append(env, key+"="+v)
		}
	}
	return env
}

func ensurePathOutside(root, candidate string) error {
	resolvedRoot, err := filepath.EvalSymlinks(root)
	if err != nil {
		resolvedRoot = filepath.Clean(root)
	}
	resolvedCand, err := filepath.EvalSymlinks(candidate)
	if err != nil {
		resolvedCand = filepath.Clean(candidate)
	}
	rel, err := filepath.Rel(resolvedRoot, resolvedCand)
	if err != nil {
		return nil
	}
	if rel == "." || (rel != ".." && !strings.HasPrefix(rel, ".."+string(os.PathSeparator))) {
		return fmt.Errorf("refusing binary %q inside untrusted repository checkout", candidate)
	}
	return nil
}
