package main

import (
	"context"
	"encoding/json/v2"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"time"
)

// toolNames are the developer tools both arms get, each resolved once from the
// operator's PATH and linked into a per-arm bin directory. Only that directory
// and the system directories are on an arm's PATH, so no DevCouncil, Waylode or
// GitPulse binary (several live beside cargo's and Go's) can be reached in V,
// and no build-lease shim stands between an agent and its toolchain.
var toolNames = []string{
	"git", "rg", "go", "gofmt", "node", "npm", "npx", "bun", "bunx",
	"cargo", "rustc", "rustup", "rustfmt", "cargo-clippy", "clippy-driver",
	"python3", "python", "pytest", "jq", "make", "fd", "gopls",
}

var systemPath = []string{"/usr/bin", "/bin", "/usr/sbin", "/sbin"}

// leaseShim marks a PATH entry that wraps a toolchain in a build lease. Those
// are skipped when resolving a tool, so an arm runs the real binary.
func leaseShim(dir string) bool {
	return strings.Contains(dir, "lease-bin") || strings.Contains(dir, ".gitpulse") || strings.Contains(dir, "Waylode") || strings.Contains(dir, "GitPulse")
}

func resolveTool(name string) (string, bool) {
	for _, dir := range filepath.SplitList(os.Getenv("PATH")) {
		if dir == "" || leaseShim(dir) || strings.HasSuffix(dir, "/.local/bin") {
			continue
		}
		p := filepath.Join(dir, name)
		if st, err := os.Stat(p); err == nil && !st.IsDir() && st.Mode()&0o111 != 0 {
			return p, true
		}
	}
	return "", false
}

var binOnce sync.Map // arm -> *binResult

type binResult struct {
	once sync.Once
	dir  string
	err  error
}

// armBin builds the bin directory an arm sees, once per process, so a
// running agent never sees a tool vanish while another unit relinks it.
func (c *config) armBin(arm string) (string, error) {
	v, _ := binOnce.LoadOrStore(arm, &binResult{})
	r := v.(*binResult)
	r.once.Do(func() { r.dir, r.err = c.buildBin(arm) })
	return r.dir, r.err
}

func (c *config) buildBin(arm string) (string, error) {
	dir := filepath.Join(c.bench, "bin", arm)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return "", err
	}
	link := func(name, target string) error {
		p := filepath.Join(dir, name)
		if cur, err := os.Readlink(p); err == nil && cur == target {
			return nil
		}
		tmp := p + ".new"
		_ = os.Remove(tmp)
		if err := os.Symlink(target, tmp); err != nil {
			return err
		}
		return os.Rename(tmp, p)
	}
	for _, n := range toolNames {
		if p, ok := resolveTool(n); ok {
			if err := link(n, p); err != nil {
				return "", err
			}
		}
	}
	if treated(arm) && c.binFor(arm) != "" {
		if err := link("devmap", c.binFor(arm)); err != nil {
			return "", err
		}
	}
	if retrievalArm(arm) && c.dcgrepBin != "" {
		if err := link("dcgrep", c.dcgrepBin); err != nil {
			return "", err
		}
	}
	return dir, nil
}

// armEnv is the complete environment of an agent run, a hidden-test run or an
// install step. It is built from nothing: the operator's shell profile,
// Claude settings, plugins and hooks are not inherited. Toolchain caches point
// at the operator's (content-addressed, safe to share); HOME is the arm's own.
func (c *config) armEnv(arm, home, tmp string) ([]string, error) {
	bin, err := c.armBin(arm)
	if err != nil {
		return nil, err
	}
	real, _ := os.UserHomeDir()
	envOr := func(key, fallback string) string {
		if v := os.Getenv(key); v != "" {
			return v
		}
		return fallback
	}
	gopath := envOr("GOPATH", filepath.Join(real, "go"))
	gomodcache := envOr("GOMODCACHE", filepath.Join(gopath, "pkg", "mod"))
	cargoHome := envOr("CARGO_HOME", filepath.Join(real, ".cargo"))
	rustupHome := envOr("RUSTUP_HOME", filepath.Join(real, ".rustup"))
	gocache := filepath.Join(c.bench, "cache", "go-build")
	env := []string{
		"HOME=" + home,
		"USER=" + os.Getenv("USER"),
		"LOGNAME=" + os.Getenv("USER"),
		"LANG=en_US.UTF-8",
		"SHELL=/bin/bash",
		"TERM=dumb",
		"TMPDIR=" + tmp,
		// Claude Code 2.1.332 ignores TMPDIR for its own task outputs and
		// writes them under /private/tmp/claude-<uid>, shared with every
		// other session on the host (measured: two runs globbed
		// /private/tmp/claude-501/*/*/tasks/). This moves them into the run.
		"CLAUDE_CODE_TMPDIR=" + tmp,
		"PATH=" + strings.Join(append([]string{bin}, systemPath...), ":"),
		"CLAUDE_CONFIG_DIR=" + filepath.Join(home, ".claude"),
		"DISABLE_AUTOUPDATER=1",
		"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1",
		"GOPATH=" + gopath,
		"GOMODCACHE=" + gomodcache,
		"GOCACHE=" + gocache,
		"GOFLAGS=-p=2",
		"GOMAXPROCS=4",
		"GOTOOLCHAIN=local",
		"GOTELEMETRY=off",
		// The repositories' own wrappers build with cgo off (Jarvis's dev
		// tool sets it on every step; Manvi's study binaries are CGO_ENABLED=0).
		"CGO_ENABLED=0",
		"CARGO_HOME=" + cargoHome,
		"RUSTUP_HOME=" + rustupHome,
		"CARGO_BUILD_JOBS=2",
		"RUST_TEST_THREADS=2",
	}
	if contextPackEnabled(arm) {
		env = append(env, "DEVMAP_EXP_CONTEXT_PACK=1")
	}
	return env, nil
}

// LaunchSpec is what the parent hands to "agenttokens launch" through a file,
// so the credential injector sits between them and nothing else does.
type LaunchSpec struct {
	Argv   []string `json:"argv"`
	Dir    string   `json:"dir"`
	Env    []string `json:"env"`
	Stdout string   `json:"stdout"`
	Stderr string   `json:"stderr"`
	WallNS int64    `json:"wall_ns"`
}

// launch runs under anthropic-account exec: it passes on the ANTHROPIC_*
// credential that tool injected, and nothing else from its own environment.
func launch(specPath string) error {
	b, err := os.ReadFile(specPath)
	if err != nil {
		return err
	}
	var s LaunchSpec
	if err := json.Unmarshal(b, &s); err != nil {
		return err
	}
	env := append([]string{}, s.Env...)
	found := false
	// Only the credential, its endpoint and its workspace pass; the injector's
	// fallback key stays behind. A key that is not scoped to a workspace needs
	// the workspace id as a request header, which Claude Code sends from
	// ANTHROPIC_CUSTOM_HEADERS.
	for _, name := range []string{"ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL"} {
		if v := os.Getenv(name); v != "" {
			env = append(env, name+"="+v)
			found = found || name != "ANTHROPIC_BASE_URL"
		}
	}
	if ws := os.Getenv("ANTHROPIC_WORKSPACE_ID"); ws != "" {
		env = append(env, "ANTHROPIC_CUSTOM_HEADERS=anthropic-workspace-id: "+ws)
	}
	if !found {
		return errors.New("no ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN was injected; refusing to run on whatever login Claude Code would find")
	}
	out, err := os.Create(s.Stdout)
	if err != nil {
		return err
	}
	defer out.Close()
	errf, err := os.Create(s.Stderr)
	if err != nil {
		return err
	}
	defer errf.Close()
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(s.WallNS))
	defer cancel()
	cmd := exec.CommandContext(ctx, s.Argv[0], s.Argv[1:]...)
	cmd.Dir, cmd.Env, cmd.Stdout, cmd.Stderr = s.Dir, env, out, errf
	cmd.Stdin = nil
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Cancel = func() error { return syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL) }
	cmd.WaitDelay = 10 * time.Second
	err = cmd.Run()
	if ctx.Err() != nil {
		return fmt.Errorf("wall-clock bound %s reached", time.Duration(s.WallNS))
	}
	return err
}

// claudeRun runs one Claude Code session through the credential injector and
// returns the launcher's error (nil, an exit status, or the wall bound).
func (c *config) claudeRun(dir, home, tmp, arm, prompt, stdout, stderr, model string, wall time.Duration) error {
	env, err := c.armEnv(arm, home, tmp)
	if err != nil {
		return err
	}
	argv := []string{c.claudeBin, "-p", prompt,
		"--model", model,
		"--output-format", "stream-json", "--verbose",
		"--permission-mode", "bypassPermissions",
		"--no-session-persistence",
		"--max-budget-usd", fmt.Sprintf("%.2f", c.runCapUSD),
		"--disallowedTools", "WebFetch", "WebSearch",
	}
	spec := LaunchSpec{Argv: argv, Dir: dir, Env: env, Stdout: stdout, Stderr: stderr, WallNS: int64(wall)}
	b, err := json.Marshal(spec)
	if err != nil {
		return err
	}
	specPath := stdout + ".spec.json"
	if err := os.WriteFile(specPath, b, 0o600); err != nil {
		return err
	}
	self, err := os.Executable()
	if err != nil {
		return err
	}
	cmd := exec.Command(c.acctBin, "exec", "--", self, "launch", specPath)
	out, err := cmd.CombinedOutput()
	if err != nil {
		return fmt.Errorf("%w: %s", err, tail(string(out), 1500))
	}
	return nil
}
