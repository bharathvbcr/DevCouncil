package prgateapp

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// AutoFixPushRequest carries the verified patch and scoped credentials needed
// to push one auto-fix commit to a non-fork PR head branch.
type AutoFixPushRequest struct {
	CloneURL      string
	HeadRef       string
	HeadSHA       string
	WriteToken    string // short-lived contents:write token minted exclusively for this push
	PatchDiff     string
	CommitMessage string
}

// AutoFixPusher applies a verified patch and pushes one commit to the PR head
// branch. It must never merge pull requests.
type AutoFixPusher interface {
	PushAutoFix(ctx context.Context, req AutoFixPushRequest) (string, error)
}

// GitAutoFixPusher pushes a verified auto-fix patch using an ephemeral
// checkout and immediately purges the short-lived contents:write token.
type GitAutoFixPusher struct {
	Timeout time.Duration
}

// PushAutoFix fetches headSHA, applies PatchDiff, commits one commit, and
// pushes it to refs/heads/<HeadRef> on origin.
func (p *GitAutoFixPusher) PushAutoFix(ctx context.Context, req AutoFixPushRequest) (string, error) {
	if !gitrev.IsSHA40(req.HeadSHA) {
		return "", errors.New("invalid head commit SHA for auto-fix push")
	}
	if strings.TrimSpace(req.HeadRef) == "" || strings.ContainsAny(req.HeadRef, " \t\r\n:~^?*[]\\") || strings.HasPrefix(req.HeadRef, "-") {
		return "", errors.New("invalid head branch ref for auto-fix push")
	}
	if strings.TrimSpace(req.WriteToken) == "" {
		return "", errors.New("short-lived contents:write token is required for auto-fix push")
	}
	if strings.TrimSpace(req.PatchDiff) == "" {
		return "", errors.New("verified patch diff is empty")
	}
	if !strings.HasPrefix(req.CloneURL, "https://") && !isLoopbackHTTP(req.CloneURL) {
		return "", errors.New("refusing non-HTTPS repository clone URL for auto-fix push")
	}

	timeout := p.Timeout
	if timeout <= 0 {
		timeout = 2 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	workDir, err := os.MkdirTemp("", "devcouncil-autofix-push-*")
	if err != nil {
		return "", err
	}
	defer os.RemoveAll(workDir)

	repoDir := filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")
	for _, d := range []string{repoDir, homeDir, tmpSubDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return "", err
		}
	}

	baseEnv := append(allowlistedSubprocessEnv(homeDir, tmpSubDir),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
		"GIT_AUTHOR_NAME=DevCouncil Auto-Fix",
		"GIT_AUTHOR_EMAIL=devcouncil-bot@users.noreply.github.com",
		"GIT_COMMITTER_NAME=DevCouncil Auto-Fix",
		"GIT_COMMITTER_EMAIL=devcouncil-bot@users.noreply.github.com",
	)

	askpassPath := filepath.Join(workDir, "askpass.sh")
	tokenPath := filepath.Join(workDir, "token")
	if err := os.WriteFile(tokenPath, []byte(req.WriteToken), 0o600); err != nil {
		return "", err
	}
	script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
	if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
		_ = os.Remove(tokenPath)
		return "", err
	}
	purgeAuth := func() {
		_ = os.Remove(tokenPath)
		_ = os.Remove(askpassPath)
	}
	defer purgeAuth()

	authEnv := append(append([]string(nil), baseEnv...), "GIT_ASKPASS="+askpassPath)

	gitRun := func(env []string, stdin string, args ...string) (string, error) {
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
		if stdin != "" {
			cmd.Stdin = strings.NewReader(stdin)
		}
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
		if timedOut {
			return "", fmt.Errorf("git %s timed out", args[0])
		}
		if runErr != nil {
			return "", fmt.Errorf("git %s failed: %w", args[0], runErr)
		}
		return strings.TrimSpace(stdout.String()), nil
	}

	if _, err := gitRun(authEnv, "", "init", "--quiet"); err != nil {
		return "", err
	}
	if _, err := gitRun(authEnv, "", "remote", "add", "origin", req.CloneURL); err != nil {
		return "", err
	}
	if _, err := gitRun(authEnv, "", "fetch", "--no-tags", "--depth=1", "origin", req.HeadSHA); err != nil {
		return "", err
	}
	if _, err := gitRun(baseEnv, "", "checkout", "--detach", "--force", req.HeadSHA); err != nil {
		return "", err
	}
	if _, err := gitRun(baseEnv, req.PatchDiff, "apply", "--whitespace=nowarn", "-"); err != nil {
		return "", fmt.Errorf("apply verified auto-fix patch: %w", err)
	}
	if _, err := gitRun(baseEnv, "", "add", "-A"); err != nil {
		return "", err
	}
	msg := strings.TrimSpace(req.CommitMessage)
	if msg == "" {
		msg = "fix: apply verified DevCouncil PR review auto-fix"
	}
	if _, err := gitRun(baseEnv, "", "commit", "--no-verify", "-m", msg); err != nil {
		return "", err
	}
	newSHA, err := gitRun(baseEnv, "", "rev-parse", "HEAD")
	if err != nil {
		return "", err
	}
	if _, err := gitRun(authEnv, "", "push", "origin", "HEAD:refs/heads/"+req.HeadRef); err != nil {
		return "", err
	}
	purgeAuth()
	return newSHA, nil
}
