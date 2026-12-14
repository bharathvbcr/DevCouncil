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
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// subprocessWaitDelay bounds how long a child's output pipes may stay open
// after it is killed at the deadline, so a grandchild holding them cannot keep
// the run alive (the group kill reaches it; this bounds the reap).
const subprocessWaitDelay = 5 * time.Second

const (
	// defaultInitialFetchDepth is the initial shallow fetch depth for PR base
	// and head commits, large enough to resolve merge-base in one fetch for
	// typical PRs without downloading full repository history.
	defaultInitialFetchDepth = 50
	// defaultMaxFetchDepth caps the cumulative shallow depth fetched per commit
	// across the initial fetch and all deepen retries.
	defaultMaxFetchDepth = 2000
	// defaultMaxDeepenAttempts caps how many `--deepen` retries Run will make
	// after the initial fetch.
	defaultMaxDeepenAttempts = 8
)

// RunRequest carries the validated PR parameters handed to a gate Runner.
type RunRequest struct {
	Owner        string
	Repo         string
	CloneURL     string
	InstallToken string
	BaseSHA      string
	HeadSHA      string
	PullNumber   int
	Private      bool
}

// Runner executes `devcouncil pr-gate` against a pull request and returns the
// parsed `devcouncil.pr_gate/v1` report.
type Runner interface {
	Run(ctx context.Context, req RunRequest) (prgate.Report, error)
}

// AutoFixPatchRequest carries the validated PR parameters handed to a
// credential-free auto-fix patch runner.
type AutoFixPatchRequest struct {
	Owner        string
	Repo         string
	CloneURL     string
	InstallToken string
	BaseSHA      string
	HeadSHA      string
	HeadRef      string
	PullNumber   int
	Private      bool
	MaxFiles     int
	MaxBytes     int64
}

// AutoFixPatchResult is the validated file-change manifest produced inside a
// credential-free detached checkout for publication via GitHub Git Data API.
type AutoFixPatchResult struct {
	Changes       []AutoFixFileChange
	CommitMessage string
	Summary       string
}

// AutoFixRunner invokes Manvi inside a credential-free detached checkout and
// returns a validated file-change manifest and commit message.
type AutoFixRunner interface {
	RunAutoFixPatch(ctx context.Context, req AutoFixPatchRequest) (AutoFixPatchResult, error)
}

// CLIRunner shallow-clones the PR head and base commits into an ephemeral
// temporary directory (treating the checkout strictly as untrusted data) and
// runs the pinned external `devcouncil pr-gate` or `manvi` binary.
type CLIRunner struct {
	DevCouncilBin     string
	DevMapBin         string
	DCVerifyBin       string
	DCRedactBin       string
	ManviBin          string
	BuildIndex        bool
	Timeout           time.Duration
	InitialFetchDepth int
	MaxFetchDepth     int
	MaxDeepenAttempts int
}

// Run performs an ephemeral shallow fetch of base and head commits — deepening
// in bounded exponential steps until `git merge-base` succeeds — with hooks,
// fsmonitor, global/system gitconfig, and file:// protocol disabled, strict
// allowlisted subprocess environment, and credentials deleted immediately after
// the fetch loop before `git checkout` or `devcouncil pr-gate` runs.
func (r *CLIRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	if !gitrev.IsSHA40(req.BaseSHA) || !gitrev.IsSHA40(req.HeadSHA) {
		return prgate.Report{}, errors.New("invalid base or head commit SHA")
	}
	if strings.TrimSpace(r.DevCouncilBin) == "" {
		return prgate.Report{}, errors.New("devcouncil binary path is not configured")
	}
	if strings.TrimSpace(req.CloneURL) == "" {
		return prgate.Report{}, errors.New("repository clone URL is empty")
	}
	if !strings.HasPrefix(req.CloneURL, "https://") && !isLoopbackHTTP(req.CloneURL) {
		return prgate.Report{}, errors.New("refusing non-HTTPS repository clone URL")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	workDir, err := os.MkdirTemp("", "devcouncil-app-run-*")
	if err != nil {
		return prgate.Report{}, fmt.Errorf("create ephemeral workdir: %w", err)
	}
	defer os.RemoveAll(workDir)

	repoDir := filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")
	for _, d := range []string{repoDir, homeDir, tmpSubDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return prgate.Report{}, err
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
			return prgate.Report{}, err
		}
		script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
		if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
			_ = os.Remove(tokenPath)
			return prgate.Report{}, err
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
		hardened := append([]string{
			"-c", "core.hooksPath=/dev/null",
			"-c", "core.fsmonitor=false",
			"-c", "protocol.file.allow=never",
			"-c", "submodule.recurse=false",
		}, args...)
		cmd := exec.CommandContext(runCtx, "git", hardened...)
		proc.ConfigureGroup(cmd)
		cmd.WaitDelay = subprocessWaitDelay
		cmd.Dir = repoDir
		cmd.Env = env
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		err, timedOut := proc.RunBounded(runCtx, cmd.Run)
		if timedOut {
			return "", fmt.Errorf("git %s did not finish within the run's deadline", args[0])
		}
		if err != nil {
			return "", fmt.Errorf("git %s failed: %w", args[0], err)
		}
		return strings.TrimSpace(stdout.String()), nil
	}

	initialDepth := r.InitialFetchDepth
	if initialDepth <= 0 {
		initialDepth = defaultInitialFetchDepth
	}
	maxDepth := r.MaxFetchDepth
	if maxDepth <= 0 {
		maxDepth = defaultMaxFetchDepth
	}
	if maxDepth < initialDepth {
		maxDepth = initialDepth
	}
	maxDeepenAttempts := r.MaxDeepenAttempts
	if maxDeepenAttempts <= 0 {
		maxDeepenAttempts = defaultMaxDeepenAttempts
	}

	noAuthGitEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)

	if _, err := gitRun(fetchEnv, "init", "--quiet"); err != nil {
		return prgate.Report{}, err
	}
	if _, err := gitRun(fetchEnv, "remote", "add", "origin", req.CloneURL); err != nil {
		return prgate.Report{}, err
	}
	// Avoid --filter=blob:none: partial clones configure a promisor remote that
	// triggers lazy network fetches during checkout and `devcouncil pr-gate`,
	// breaking private repositories after purgeAuthFiles() deletes the token.
	if _, err := gitRun(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--depth=%d", initialDepth), "origin", req.BaseSHA, req.HeadSHA); err != nil {
		return prgate.Report{}, err
	}

	shallowPath := filepath.Join(repoDir, ".git", "shallow")
	fetchedDepth := initialDepth
	deepenStep := initialDepth
	for attempt := 0; ; attempt++ {
		mb, mbErr := gitRun(noAuthGitEnv, "merge-base", req.BaseSHA, req.HeadSHA)
		if mbErr == nil && gitrev.IsSHA40(mb) {
			break
		}
		if runCtx.Err() != nil {
			if mbErr != nil {
				return prgate.Report{}, mbErr
			}
			return prgate.Report{}, runCtx.Err()
		}
		if _, statErr := os.Stat(shallowPath); statErr != nil {
			if errors.Is(statErr, os.ErrNotExist) {
				if mbErr != nil {
					return prgate.Report{}, fmt.Errorf("git merge-base failed after fetching full reachable history (unrelated histories): %w", mbErr)
				}
				return prgate.Report{}, fmt.Errorf("git merge-base returned invalid commit SHA %q after fetching full reachable history", mb)
			}
			return prgate.Report{}, fmt.Errorf("stat shallow marker: %w", statErr)
		}
		if attempt >= maxDeepenAttempts || fetchedDepth >= maxDepth {
			if mbErr != nil {
				return prgate.Report{}, fmt.Errorf("git merge-base did not resolve within shallow fetch depth limit (%d): %w", fetchedDepth, mbErr)
			}
			return prgate.Report{}, fmt.Errorf("git merge-base returned invalid commit SHA %q within shallow fetch depth limit (%d)", mb, fetchedDepth)
		}
		step := deepenStep
		if remaining := maxDepth - fetchedDepth; step > remaining {
			step = remaining
		}
		if _, err := gitRun(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--deepen=%d", step), "origin", req.BaseSHA, req.HeadSHA); err != nil {
			return prgate.Report{}, err
		}
		fetchedDepth += step
		deepenStep *= 2
	}

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before checking out
	// untrusted tree data or invoking `devcouncil pr-gate`.
	purgeAuthFiles()

	if _, err := gitRun(noAuthGitEnv, "checkout", "--detach", "--force", req.HeadSHA); err != nil {
		return prgate.Report{}, err
	}
	actualHead, err := gitRun(noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil {
		return prgate.Report{}, err
	}
	if actualHead != req.HeadSHA {
		return prgate.Report{}, fmt.Errorf("checkout HEAD mismatch: got %s, expected %s", actualHead, req.HeadSHA)
	}

	// Ensure all pinned tool binaries live strictly outside the untrusted checkout.
	for _, bin := range []string{r.DevCouncilBin, r.DevMapBin, r.DCVerifyBin, r.DCRedactBin} {
		if bin == "" {
			continue
		}
		if err := ensurePathOutside(repoDir, bin); err != nil {
			return prgate.Report{}, err
		}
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
		return prgate.Report{}, fmt.Errorf("devcouncil pr-gate did not finish within %s", timeout)
	}

	// `devcouncil pr-gate` exits 1 on findings and 2 on degraded/error while
	// still emitting a valid JSON report to `--json-out`.
	reportBytes, readErr := os.ReadFile(jsonOut)
	if readErr != nil {
		if runErr != nil {
			return prgate.Report{}, fmt.Errorf("devcouncil pr-gate execution failed: %w", runErr)
		}
		return prgate.Report{}, fmt.Errorf("read pr-gate report: %w", readErr)
	}
	var report prgate.Report
	if err := json.Unmarshal(reportBytes, &report); err != nil {
		return prgate.Report{}, fmt.Errorf("decode pr-gate report: %w", err)
	}
	return report, nil
}

// RunAutoFixPatch preserves the exact CLIRunner credential-purging and detached
// checkout invariants, invokes Manvi inside the credential-free detached
// workdir (with zero write tokens in the environment), and returns a validated
// file-change manifest and commit message for GitHub API publication.
func (r *CLIRunner) RunAutoFixPatch(ctx context.Context, req AutoFixPatchRequest) (AutoFixPatchResult, error) {
	if !gitrev.IsSHA40(req.BaseSHA) || !gitrev.IsSHA40(req.HeadSHA) {
		return AutoFixPatchResult{}, errors.New("invalid base or head commit SHA")
	}
	if strings.TrimSpace(r.ManviBin) == "" {
		return AutoFixPatchResult{}, errors.New("manvi binary path is not configured")
	}
	if strings.TrimSpace(req.CloneURL) == "" {
		return AutoFixPatchResult{}, errors.New("repository clone URL is empty")
	}
	if !strings.HasPrefix(req.CloneURL, "https://") && !isLoopbackHTTP(req.CloneURL) {
		return AutoFixPatchResult{}, errors.New("refusing non-HTTPS repository clone URL")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	workDir, err := os.MkdirTemp("", "devcouncil-app-autofix-*")
	if err != nil {
		return AutoFixPatchResult{}, fmt.Errorf("create ephemeral workdir: %w", err)
	}
	defer os.RemoveAll(workDir)

	repoDir := filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")
	for _, d := range []string{repoDir, homeDir, tmpSubDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return AutoFixPatchResult{}, err
		}
	}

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
			return AutoFixPatchResult{}, err
		}
		script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
		if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
			_ = os.Remove(tokenPath)
			return AutoFixPatchResult{}, err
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
		hardened := append([]string{
			"-c", "core.hooksPath=/dev/null",
			"-c", "core.fsmonitor=false",
			"-c", "protocol.file.allow=never",
			"-c", "submodule.recurse=false",
		}, args...)
		cmd := exec.CommandContext(runCtx, "git", hardened...)
		proc.ConfigureGroup(cmd)
		cmd.WaitDelay = subprocessWaitDelay
		cmd.Dir = repoDir
		cmd.Env = env
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		err, timedOut := proc.RunBounded(runCtx, cmd.Run)
		if timedOut {
			return "", fmt.Errorf("git %s did not finish within the run's deadline", args[0])
		}
		if err != nil {
			return "", fmt.Errorf("git %s failed: %w", args[0], err)
		}
		return stdout.String(), nil
	}

	if _, err := gitRun(fetchEnv, "init", "--quiet"); err != nil {
		return AutoFixPatchResult{}, err
	}
	if _, err := gitRun(fetchEnv, "remote", "add", "origin", req.CloneURL); err != nil {
		return AutoFixPatchResult{}, err
	}
	if _, err := gitRun(fetchEnv, "fetch", "--no-tags", "--depth=1", "origin", req.BaseSHA, req.HeadSHA); err != nil {
		return AutoFixPatchResult{}, err
	}

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before checking out
	// untrusted tree data or invoking Manvi.
	purgeAuthFiles()

	noAuthGitEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)
	if _, err := gitRun(noAuthGitEnv, "checkout", "--detach", "--force", req.HeadSHA); err != nil {
		return AutoFixPatchResult{}, err
	}
	actualHead, err := gitRun(noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil {
		return AutoFixPatchResult{}, err
	}
	if strings.TrimSpace(actualHead) != req.HeadSHA {
		return AutoFixPatchResult{}, fmt.Errorf("checkout HEAD mismatch: got %s, expected %s", strings.TrimSpace(actualHead), req.HeadSHA)
	}

	manviBin, err := resolveBinaryPath(r.ManviBin)
	if err != nil {
		return AutoFixPatchResult{}, fmt.Errorf("resolve manvi binary: %w", err)
	}
	// Ensure Manvi and any supporting binaries live strictly outside the untrusted checkout.
	for _, bin := range []string{manviBin, r.DevCouncilBin, r.DevMapBin, r.DCVerifyBin, r.DCRedactBin} {
		if bin == "" {
			continue
		}
		if err := ensurePathOutside(repoDir, bin); err != nil {
			return AutoFixPatchResult{}, err
		}
	}

	commitMsgPath := filepath.Join(workDir, "autofix-commit-message.txt")
	args := []string{
		"autofix",
		"--repo", repoDir,
		"--base", req.BaseSHA,
		"--head", req.HeadSHA,
		"--commit-message-out", commitMsgPath,
	}
	// #nosec G204 -- manviBin is operator-configured (MANVI_BIN/--manvi-bin), resolved to an absolute path, and verified outside repoDir.
	// nosemgrep: go.lang.security.audit.dangerous-exec-command
	cmd := exec.CommandContext(runCtx, manviBin, args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = repoDir
	// Strictly credential-free environment: zero GitHub tokens, zero askpass.
	cmd.Env = append(append([]string(nil), noAuthGitEnv...), "GOTOOLCHAIN=local")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
	if timedOut {
		return AutoFixPatchResult{}, fmt.Errorf("manvi autofix did not finish within %s", timeout)
	}
	if runErr != nil {
		return AutoFixPatchResult{}, fmt.Errorf("manvi autofix execution failed: %w", runErr)
	}

	statusOut, err := gitRun(noAuthGitEnv, "status", "--porcelain=v1", "-z", "--untracked-files=all")
	if err != nil {
		return AutoFixPatchResult{}, fmt.Errorf("inspect autofix working tree: %w", err)
	}
	changes, err := collectValidatedWorkingTreeChanges(repoDir, statusOut, req.MaxFiles, req.MaxBytes)
	if err != nil {
		return AutoFixPatchResult{}, err
	}

	commitMsg := ""
	if rawMsg, err := os.ReadFile(commitMsgPath); err == nil {
		commitMsg = strings.TrimSpace(string(rawMsg))
	}
	if commitMsg == "" {
		commitMsg = fmt.Sprintf("fix: apply DevCouncil PR Gate auto-fix (%d file(s))", len(changes))
	}
	return AutoFixPatchResult{
		Changes:       changes,
		CommitMessage: commitMsg,
		Summary:       strings.TrimSpace(stdout.String()),
	}, nil
}

func collectValidatedWorkingTreeChanges(repoDir, statusPorcelainZ string, maxFiles int, maxBytes int64) ([]AutoFixFileChange, error) {
	resolvedRepo, err := filepath.EvalSymlinks(repoDir)
	if err != nil {
		resolvedRepo = filepath.Clean(repoDir)
	}

	entries := strings.Split(statusPorcelainZ, "\x00")
	var changes []AutoFixFileChange
	for i := 0; i < len(entries); i++ {
		entry := entries[i]
		if len(entry) < 4 {
			continue
		}
		x, y := entry[0], entry[1]
		relPath := entry[3:]

		// Renames/copies emit an extra NUL-terminated original path in porcelain -z.
		if x == 'R' || x == 'C' || y == 'R' || y == 'C' {
			if i+1 < len(entries) {
				oldPath := entries[i+1]
				i++
				if x == 'R' || y == 'R' {
					changes = append(changes, AutoFixFileChange{
						Path:    filepath.ToSlash(oldPath),
						Mode:    "100644",
						Deleted: true,
					})
				}
			}
		}

		slashPath := filepath.ToSlash(relPath)
		if x == 'D' || y == 'D' {
			changes = append(changes, AutoFixFileChange{
				Path:    slashPath,
				Mode:    "100644",
				Deleted: true,
			})
			continue
		}

		fullPath := filepath.Join(repoDir, filepath.FromSlash(slashPath))
		info, err := os.Lstat(fullPath)
		if err != nil {
			return nil, fmt.Errorf("%w: stat changed file %q: %v", ErrPatchRejected, slashPath, err)
		}
		if info.Mode()&os.ModeSymlink != 0 {
			return nil, fmt.Errorf("%w: symlink %q is prohibited", ErrPatchRejected, slashPath)
		}
		if info.IsDir() {
			continue
		}
		// Ensure resolved path stays strictly inside repoDir (blocks symlinked parent escapes).
		resolvedPath, err := filepath.EvalSymlinks(fullPath)
		if err != nil {
			return nil, fmt.Errorf("%w: resolve path %q: %v", ErrPatchRejected, slashPath, err)
		}
		relToRoot, err := filepath.Rel(resolvedRepo, resolvedPath)
		if err != nil || relToRoot == ".." || strings.HasPrefix(relToRoot, ".."+string(os.PathSeparator)) {
			return nil, fmt.Errorf("%w: symlink escape detected for %q", ErrPatchRejected, slashPath)
		}

		content, err := os.ReadFile(fullPath)
		if err != nil {
			return nil, fmt.Errorf("read changed file %q: %w", slashPath, err)
		}
		mode := "100644"
		if info.Mode()&0o111 != 0 {
			mode = "100755"
		}
		changes = append(changes, AutoFixFileChange{
			Path:    slashPath,
			Content: content,
			Mode:    mode,
		})
	}

	if err := ValidateAutoFixChanges(changes, maxFiles, maxBytes); err != nil {
		return nil, err
	}
	return changes, nil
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

func resolveBinaryPath(bin string) (string, error) {
	bin = strings.TrimSpace(bin)
	if bin == "" {
		return "", errors.New("binary path is empty")
	}
	resolved := bin
	if filepath.Base(bin) == bin {
		lookedUp, err := exec.LookPath(bin)
		if err != nil {
			return "", fmt.Errorf("resolve binary %q on PATH: %w", bin, err)
		}
		resolved = lookedUp
	}
	absPath, err := filepath.Abs(resolved)
	if err != nil {
		return "", fmt.Errorf("resolve absolute binary path %q: %w", bin, err)
	}
	if evalPath, err := filepath.EvalSymlinks(absPath); err == nil {
		return evalPath, nil
	}
	return absPath, nil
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
