package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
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
	// ReasonCodeAgenticCapReached matches gitpulse-relay HTTP 402 error code.
	ReasonCodeAgenticCapReached = "pr_gate_agentic_cap_reached"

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

// AgenticCapReachedError signals that gitpulse-relay rejected a proxied agentic
// inference call with HTTP 402 because the PR Gate agentic spend cap reached zero.
// Workers must stop agentic execution immediately while preserving completed
// deterministic static findings.
type AgenticCapReachedError struct {
	ReasonCode string
	Step       string
	Message    string
}

func (e *AgenticCapReachedError) Error() string {
	code := e.ReasonCode
	if code == "" {
		code = ReasonCodeAgenticCapReached
	}
	if e.Message != "" {
		return fmt.Sprintf("%s: %s", code, e.Message)
	}
	return code
}

// RunRequest carries the validated PR parameters handed to a gate Runner.
// Hosted agentic inference is routed strictly through InferenceProxyURL using
// the relay-issued short-lived InferenceProxyToken — never direct Bedrock keys.
type RunRequest struct {
	Owner                 string
	Repo                  string
	CloneURL              string
	InstallToken          string
	BaseSHA               string
	HeadSHA               string
	PullNumber            int
	Private               bool
	AgenticReviewsAllowed bool
	AutofixCommitsAllowed bool
	InferenceProxyURL     string
	InferenceProxyToken   string
}

// Runner executes `devcouncil pr-gate` against a pull request and returns the
// parsed `devcouncil.pr_gate/v1` report.
type Runner interface {
	Run(ctx context.Context, req RunRequest) (prgate.Report, error)
}

// CLIRunner shallow-clones the PR head and base commits into an ephemeral
// temporary directory (treating the checkout strictly as untrusted data) and
// runs the pinned external `devcouncil pr-gate` binary.
type CLIRunner struct {
	DevCouncilBin     string
	DevMapBin         string
	DCVerifyBin       string
	DCRedactBin       string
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
	cmdEnv := append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	if req.Private && (req.AgenticReviewsAllowed || req.AutofixCommitsAllowed) &&
		strings.TrimSpace(req.InferenceProxyURL) != "" &&
		strings.TrimSpace(req.InferenceProxyToken) != "" {
		cmdEnv = append(cmdEnv,
			"DEVCOUNCIL_PR_GATE_PROXY_URL="+strings.TrimSpace(req.InferenceProxyURL),
			"DEVCOUNCIL_PR_GATE_PROXY_TOKEN="+strings.TrimSpace(req.InferenceProxyToken),
			fmt.Sprintf("DEVCOUNCIL_PR_GATE_AGENTIC_REVIEWS=%t", req.AgenticReviewsAllowed),
			fmt.Sprintf("DEVCOUNCIL_PR_GATE_AUTOFIX_COMMITS=%t", req.AutofixCommitsAllowed),
		)
	}
	cmd.Env = cmdEnv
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

// ProxyInferenceRequest is sent by a worker to gitpulse-relay /v1/pr-gate/inference-proxy.
// Zero pricing or billing fields exist here; all metering is owned by gitpulse-relay.
type ProxyInferenceRequest struct {
	Capability     string          `json:"capability"`
	Mode           string          `json:"mode"` // "flex" or "batch"
	ModelID        string          `json:"model_id"`
	EgressRedacted bool            `json:"egress_redacted"`
	Payload        json.RawMessage `json:"payload"`
}

// ProxyInferenceResponse is the metered response returned by gitpulse-relay.
type ProxyInferenceResponse struct {
	RequestID  string          `json:"request_id"`
	ModelID    string          `json:"model_id"`
	Mode       string          `json:"mode"`
	Output     json.RawMessage `json:"output"`
	CapReached bool            `json:"cap_reached"`
}

// InvokeRelayInferenceProxy sends a single egress-redacted agentic inference
// request to the relay proxy using the short-lived scoped Bearer token.
// On HTTP 402 (pr_gate_agentic_cap_reached), it returns *AgenticCapReachedError
// so the caller halts agentic work immediately and preserves static findings.
func InvokeRelayInferenceProxy(
	ctx context.Context,
	httpClient *http.Client,
	proxyURL string,
	scopedToken string,
	req ProxyInferenceRequest,
) (ProxyInferenceResponse, error) {
	endpoint := strings.TrimSpace(proxyURL)
	token := strings.TrimSpace(scopedToken)
	if endpoint == "" || token == "" {
		return ProxyInferenceResponse{}, errors.New("relay inference proxy endpoint and scoped token are required")
	}
	if !strings.HasPrefix(endpoint, "https://") && !isLoopbackHTTP(endpoint) {
		return ProxyInferenceResponse{}, errors.New("relay inference proxy URL must use https://")
	}
	if !req.EgressRedacted {
		return ProxyInferenceResponse{}, errors.New("inference payload must be egress-redacted before proxying")
	}
	body, err := json.Marshal(req)
	if err != nil {
		return ProxyInferenceResponse{}, err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(body))
	if err != nil {
		return ProxyInferenceResponse{}, err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set("Authorization", "Bearer "+token)
	httpReq.Header.Set("User-Agent", "devcouncil-pr-gate-app")

	client := httpClient
	if client == nil {
		client = &http.Client{Timeout: 60 * time.Second}
	}
	resp, err := client.Do(httpReq)
	if err != nil {
		return ProxyInferenceResponse{}, fmt.Errorf("relay inference proxy unreachable: %w", err)
	}
	defer resp.Body.Close()

	respBytes, err := io.ReadAll(io.LimitReader(resp.Body, 2<<20))
	if err != nil {
		return ProxyInferenceResponse{}, err
	}
	if resp.StatusCode == http.StatusPaymentRequired {
		var errBody struct {
			Code    string `json:"code"`
			Error   string `json:"error"`
			Message string `json:"message"`
		}
		_ = json.Unmarshal(respBytes, &errBody)
		code := sanitizeCode(errBody.Code)
		if code == "" {
			code = sanitizeCode(errBody.Error)
		}
		if code == "" {
			code = ReasonCodeAgenticCapReached
		}
		return ProxyInferenceResponse{}, &AgenticCapReachedError{
			ReasonCode: code,
			Step:       req.Capability,
			Message:    errBody.Message,
		}
	}
	if resp.StatusCode != http.StatusOK {
		return ProxyInferenceResponse{}, fmt.Errorf("relay inference proxy rejected request with HTTP %d", resp.StatusCode)
	}
	var out ProxyInferenceResponse
	if err := json.Unmarshal(respBytes, &out); err != nil {
		return ProxyInferenceResponse{}, fmt.Errorf("decode relay inference proxy response: %w", err)
	}
	return out, nil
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
