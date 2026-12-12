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

// RunRequest carries the validated PR or merge-group parameters handed to a gate Runner.
type RunRequest struct {
	Owner        string
	Repo         string
	CloneURL     string
	InstallToken string
	BaseRef      string
	BaseSHA      string
	HeadSHA      string
	PullNumber   int
	Private      bool
	MergeGroup   bool
}

// VerifyReport is the privacy-safe verdict produced by Manvi verification for
// the `devcouncil/verify` Check Run.
type VerifyReport struct {
	Passed    bool   `json:"passed"`
	Degraded  bool   `json:"degraded,omitempty"`
	ErrorCode string `json:"error_code,omitempty"`
	Summary   string `json:"summary,omitempty"`
}

// RunOutcome bundles the PR Gate report with patch-ID / changed-file metadata
// for the collision index and the optional Manvi verification verdict.
type RunOutcome struct {
	Report       prgate.Report
	PatchIDs     []string
	ChangedFiles []string
	Verify       *VerifyReport
}

// Runner executes `devcouncil pr-gate` against a pull request and returns the
// parsed `devcouncil.pr_gate/v1` report.
type Runner interface {
	Run(ctx context.Context, req RunRequest) (prgate.Report, error)
}

// DetailedRunner is an optional extension of Runner that also returns canonical
// `git patch-id --stable` hashes, changed file paths, and Manvi verification
// results from the same ephemeral checkout.
type DetailedRunner interface {
	RunDetailed(ctx context.Context, req RunRequest) (RunOutcome, error)
}

// VerifyRunner executes Manvi verification for a commit and returns a
// privacy-safe VerifyReport for the `devcouncil/verify` Check Run.
type VerifyRunner interface {
	Verify(ctx context.Context, req RunRequest) (VerifyReport, error)
}

// CLIRunner shallow-clones the PR head and base commits into an ephemeral
// temporary directory (treating the checkout strictly as untrusted data) and
// runs the pinned external `devcouncil pr-gate` and optional `manvi` binaries.
type CLIRunner struct {
	DevCouncilBin string
	DevMapBin     string
	DCVerifyBin   string
	DCRedactBin   string
	ManviBin      string
	BuildIndex    bool
	Timeout       time.Duration
}

// Run executes `devcouncil pr-gate` and returns the parsed report.
func (r *CLIRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	out, err := r.RunDetailed(ctx, req)
	if err != nil {
		return prgate.Report{}, err
	}
	return out.Report, nil
}

// RunDetailed performs an ephemeral shallow fetch of base and head commits
// (with hooks, fsmonitor, global/system gitconfig, and file:// protocol
// disabled, strict allowlisted subprocess environment, and credentials deleted
// immediately after `git fetch` before `git checkout`, `devcouncil pr-gate`,
// or Manvi verification runs).
func (r *CLIRunner) RunDetailed(ctx context.Context, req RunRequest) (RunOutcome, error) {
	if !gitrev.IsSHA40(req.BaseSHA) || !gitrev.IsSHA40(req.HeadSHA) {
		return RunOutcome{}, errors.New("invalid base or head commit SHA")
	}
	if strings.TrimSpace(r.DevCouncilBin) == "" {
		return RunOutcome{}, errors.New("devcouncil binary path is not configured")
	}
	if strings.TrimSpace(req.CloneURL) == "" {
		return RunOutcome{}, errors.New("repository clone URL is empty")
	}
	if !strings.HasPrefix(req.CloneURL, "https://") && !isLoopbackHTTP(req.CloneURL) {
		return RunOutcome{}, errors.New("refusing non-HTTPS repository clone URL")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	workDir, err := os.MkdirTemp("", "devcouncil-app-run-*")
	if err != nil {
		return RunOutcome{}, fmt.Errorf("create ephemeral workdir: %w", err)
	}
	defer os.RemoveAll(workDir)

	repoDir := filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")
	for _, d := range []string{repoDir, homeDir, tmpSubDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return RunOutcome{}, err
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
			return RunOutcome{}, err
		}
		script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
		if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
			_ = os.Remove(tokenPath)
			return RunOutcome{}, err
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

	if _, err := gitRun(fetchEnv, "init", "--quiet"); err != nil {
		return RunOutcome{}, err
	}
	if _, err := gitRun(fetchEnv, "remote", "add", "origin", req.CloneURL); err != nil {
		return RunOutcome{}, err
	}
	if _, err := gitRun(fetchEnv, "fetch", "--no-tags", "--depth=1", "origin", req.BaseSHA, req.HeadSHA); err != nil {
		return RunOutcome{}, err
	}

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before checking out
	// untrusted tree data or invoking `devcouncil pr-gate` or `manvi`.
	purgeAuthFiles()

	noAuthGitEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)
	if _, err := gitRun(noAuthGitEnv, "checkout", "--detach", "--force", req.HeadSHA); err != nil {
		return RunOutcome{}, err
	}
	actualHead, err := gitRun(noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil {
		return RunOutcome{}, err
	}
	if actualHead != req.HeadSHA {
		return RunOutcome{}, fmt.Errorf("checkout HEAD mismatch: got %s, expected %s", actualHead, req.HeadSHA)
	}

	// Extract canonical `git patch-id --stable` and changed file list from the
	// credential-purged checkout for the PR collision index.
	changedFiles := extractChangedFiles(gitRun, noAuthGitEnv, req.BaseSHA, req.HeadSHA)
	patchIDs := extractStablePatchIDs(runCtx, repoDir, noAuthGitEnv, req.BaseSHA, req.HeadSHA)

	// Ensure all pinned tool binaries live strictly outside the untrusted checkout.
	for _, bin := range []string{r.DevCouncilBin, r.DevMapBin, r.DCVerifyBin, r.DCRedactBin, r.ManviBin} {
		if bin == "" {
			continue
		}
		if err := ensurePathOutside(repoDir, bin); err != nil {
			return RunOutcome{}, err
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
		return RunOutcome{}, fmt.Errorf("devcouncil pr-gate did not finish within %s", timeout)
	}

	// `devcouncil pr-gate` exits 1 on findings and 2 on degraded/error while
	// still emitting a valid JSON report to `--json-out`.
	reportBytes, readErr := os.ReadFile(jsonOut)
	if readErr != nil {
		if runErr != nil {
			return RunOutcome{}, fmt.Errorf("devcouncil pr-gate execution failed: %w", runErr)
		}
		return RunOutcome{}, fmt.Errorf("read pr-gate report: %w", readErr)
	}
	var report prgate.Report
	if err := json.Unmarshal(reportBytes, &report); err != nil {
		return RunOutcome{}, fmt.Errorf("decode pr-gate report: %w", err)
	}

	var verifyRes *VerifyReport
	if strings.TrimSpace(r.ManviBin) != "" {
		vr := runManviVerify(runCtx, r.ManviBin, repoDir, workDir, baseEnv, req.BaseSHA, req.HeadSHA, timeout)
		verifyRes = &vr
	}

	return RunOutcome{
		Report:       report,
		PatchIDs:     patchIDs,
		ChangedFiles: changedFiles,
		Verify:       verifyRes,
	}, nil
}

func extractChangedFiles(gitRun func([]string, ...string) (string, error), env []string, baseSHA, headSHA string) []string {
	out, err := gitRun(env, "diff", "--name-only", baseSHA, headSHA)
	if err != nil || out == "" {
		return nil
	}
	var paths []string
	for _, line := range strings.Split(out, "\n") {
		if trimmed := strings.TrimSpace(line); trimmed != "" {
			paths = append(paths, trimmed)
		}
	}
	return sanitizeIndexPaths(paths)
}

func extractStablePatchIDs(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) []string {
	diffCmd := exec.CommandContext(ctx, "git",
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
		"diff", "--no-ext-diff", "--binary", baseSHA, headSHA,
	)
	proc.ConfigureGroup(diffCmd)
	diffCmd.WaitDelay = subprocessWaitDelay
	diffCmd.Dir = repoDir
	diffCmd.Env = env
	var diffOut bytes.Buffer
	diffCmd.Stdout = &diffOut
	if err, timedOut := proc.RunBounded(ctx, diffCmd.Run); err != nil || timedOut || diffOut.Len() == 0 {
		return nil
	}

	pidCmd := exec.CommandContext(ctx, "git",
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"patch-id", "--stable",
	)
	proc.ConfigureGroup(pidCmd)
	pidCmd.WaitDelay = subprocessWaitDelay
	pidCmd.Dir = repoDir
	pidCmd.Env = env
	pidCmd.Stdin = bytes.NewReader(diffOut.Bytes())
	var pidOut bytes.Buffer
	pidCmd.Stdout = &pidOut
	if err, timedOut := proc.RunBounded(ctx, pidCmd.Run); err != nil || timedOut {
		return nil
	}
	var ids []string
	for _, line := range strings.Split(strings.TrimSpace(pidOut.String()), "\n") {
		fields := strings.Fields(line)
		if len(fields) > 0 && fields[0] != "" {
			ids = append(ids, fields[0])
		}
	}
	return sanitizeHexHashes(ids)
}

func runManviVerify(ctx context.Context, manviBin, repoDir, workDir string, baseEnv []string, baseSHA, headSHA string, timeout time.Duration) VerifyReport {
	args := []string{
		"verify",
		"--repo", repoDir,
		"--base", baseSHA,
		"--head", headSHA,
		"--json",
	}
	cmd := exec.CommandContext(ctx, manviBin, args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = workDir
	cmd.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return VerifyReport{
			Passed:    false,
			Degraded:  true,
			ErrorCode: "manvi_verify_timeout",
			Summary:   fmt.Sprintf("Manvi verification did not finish within %s; failing closed.", timeout),
		}
	}
	var parsed struct {
		Passed    *bool  `json:"passed"`
		Degraded  bool   `json:"degraded"`
		Status    string `json:"status"`
		ErrorCode string `json:"error_code"`
		Summary   string `json:"summary"`
	}
	if len(bytes.TrimSpace(stdout.Bytes())) > 0 && json.Unmarshal(stdout.Bytes(), &parsed) == nil && (parsed.Passed != nil || parsed.Status != "") {
		passed := false
		if parsed.Passed != nil {
			passed = *parsed.Passed
		} else {
			passed = strings.EqualFold(parsed.Status, "passed") || strings.EqualFold(parsed.Status, "verified")
		}
		degraded := parsed.Degraded || strings.EqualFold(parsed.Status, "degraded") || strings.EqualFold(parsed.Status, "error")
		if degraded {
			passed = false
		}
		summary := sanitizeAnnotationText(parsed.Summary)
		if summary == "" {
			if passed {
				summary = "Manvi verification passed."
			} else if degraded {
				summary = "Manvi verification degraded; failing closed."
			} else {
				summary = "Manvi verification reported blocking findings."
			}
		}
		return VerifyReport{
			Passed:    passed && runErr == nil,
			Degraded:  degraded,
			ErrorCode: sanitizeCode(parsed.ErrorCode),
			Summary:   summary,
		}
	}
	if runErr != nil {
		return VerifyReport{
			Passed:    false,
			Degraded:  true,
			ErrorCode: "manvi_verify_failed",
			Summary:   "Manvi verification failed to complete cleanly; failing closed.",
		}
	}
	return VerifyReport{
		Passed:  true,
		Summary: "Manvi verification passed.",
	}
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
