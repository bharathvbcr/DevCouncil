package main

import (
	"bufio"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"syscall"
	"time"
)

// Row is one agent run, graded. Rows are appended to results/<tag>/runs.jsonl.
type Row struct {
	Tag          string        `json:"tag"`
	Task         string        `json:"task"`
	Stratum      string        `json:"stratum"`
	Rep          int           `json:"rep"`
	Arm          string        `json:"arm"`
	Order        string        `json:"order"`
	Model        string        `json:"model"`
	Metrics      RunMetrics    `json:"metrics"`
	Grade        Grade         `json:"grade"`
	Verify       *VerifyResult `json:"verify,omitempty"`
	Valid        bool          `json:"valid"`
	Invalid      string        `json:"invalid,omitempty"`
	Exercise     string        `json:"exercise,omitempty"`
	Censored     bool          `json:"censored,omitempty"`
	WallS        float64       `json:"wall_s"`
	LaunchErr    string        `json:"launch_err,omitempty"`
	Started      string        `json:"started"`
	Claude       string        `json:"claude_version"`
	Devmap       string        `json:"devmap_version"`
	DevmapSHA    string        `json:"devmap_sha256"`
	LoadAvg      string        `json:"loadavg"`
	PromptSuffix string        `json:"prompt_suffix,omitempty"`
	Overlay      string        `json:"overlay,omitempty"`
	// Halt, when set, stops the study. A run refused before launch (wrong
	// devmap build, disk below the floor) is not recorded and not charged, so
	// it never uses up one of the key's tries.
	Halt string `json:"-"`
}

// freeGB is the free space on the volume holding the bench, in GiB. A host
// that fills its disk mid-study would fail hidden tests for reasons that are
// not the agent's, and those fails would be graded as valid.
func freeGB(dir string) (float64, error) {
	var st syscall.Statfs_t
	if err := syscall.Statfs(dir, &st); err != nil {
		return 0, err
	}
	return float64(st.Bavail) * float64(st.Bsize) / (1 << 30), nil
}

// errPin marks a run refused because the devmap binary is not the pinned one.
// It halts the whole study: every later treated run would measure a different
// treatment than the snapshots were sealed with.
var errPin = errors.New("devmap binary is not the pinned build")

// checkPin hashes the arm's devmap binary and refuses anything but its
// pinned build. V installs no devmap and has nothing to check.
func (c *config) checkPin(arm string) (string, error) {
	if !treated(arm) {
		return "", nil
	}
	f, err := os.Open(c.binFor(arm))
	if err != nil {
		return "", fmt.Errorf("%w: %v", errPin, err)
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", fmt.Errorf("%w: %v", errPin, err)
	}
	got := hex.EncodeToString(h.Sum(nil))
	if got != c.shaFor(arm) {
		return got, fmt.Errorf("%w: %s has sha256 %s, want %s", errPin, c.binFor(arm), got, c.shaFor(arm))
	}
	return got, nil
}

func loadAvg() string {
	s, _ := output("", nil, "sysctl", "-n", "vm.loadavg")
	return strings.TrimSpace(s)
}

var versionMu sync.Mutex
var versionCache = map[string]string{}

// versions records which Claude Code and devmap builds a row ran against.
func (c *config) versions(arm string) (string, string) {
	versionMu.Lock()
	defer versionMu.Unlock()
	ver := func(bin string) string {
		if bin == "" {
			return ""
		}
		if v, ok := versionCache[bin]; ok {
			return v
		}
		v, _ := output("", nil, bin, "--version")
		versionCache[bin] = v
		return v
	}
	return ver(c.claudeBin), ver(c.binFor(arm))
}

// answerLeak names the first forbidden place a tool input reached: the bench
// data (pristine clones with full history, reversed patches, hidden tests,
// snapshots, results) or the operator's own checkouts, which hold the fixes.
func (c *config) answerLeak(inputs []string) string {
	forbidden := []string{filepath.Base(c.bench) + "/", c.devtools, "Code/devtools"}
	for _, in := range inputs {
		// The host's shared Claude temp root holds other sessions' task
		// outputs and scratchpads, the operator's included. A run's own temp
		// root is inside its work tree, so a path there never matches.
		if sharedClaudeTmp.MatchString(in) {
			return "the shared Claude temp root (/tmp/claude-*)"
		}
		for _, f := range forbidden {
			if strings.Contains(in, f) && !strings.Contains(in, filepath.Base(c.bench)+"/bin/") {
				return f
			}
		}
	}
	return ""
}

// applyOverlay lays dir over root: each file is copied to the same relative
// path, with the segment @REPO@ replaced by repo; a file named X.@delete
// removes X instead. A relative path that escapes root is refused.
func applyOverlay(dir, root, repo string) error {
	return filepath.WalkDir(dir, func(p string, d os.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		rel, err := filepath.Rel(dir, p)
		if err != nil {
			return err
		}
		rel = strings.ReplaceAll(rel, "@REPO@", repo)
		del := strings.HasSuffix(rel, ".@delete")
		rel = strings.TrimSuffix(rel, ".@delete")
		dst := filepath.Join(root, rel)
		if !strings.HasPrefix(dst, filepath.Clean(root)+string(filepath.Separator)) {
			return fmt.Errorf("%s escapes the tree", rel)
		}
		if del {
			if err := os.RemoveAll(dst); err != nil {
				return err
			}
			return nil
		}
		b, err := os.ReadFile(p)
		if err != nil {
			return err
		}
		if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
			return err
		}
		return os.WriteFile(dst, b, 0o644)
	})
}

var sharedClaudeTmp = regexp.MustCompile(`(^|[^A-Za-z0-9_.-])(/private)?/tmp/claude-`)

func fileExists(p string) bool { _, err := os.Stat(p); return err == nil }

// restore replaces the arm's working directory with its sealed snapshot, so
// every run starts from the same tree, index, HOME and empty config.
func (c *config) restore(t Task, arm string) (root string, err error) {
	if err := c.stampOK(t, arm); err != nil {
		return "", err
	}
	snap := c.snap(t.ID, arm)
	root = c.work(t.ID, arm)
	if err := os.RemoveAll(root); err != nil {
		return "", err
	}
	return root, run("", nil, "cp", "-cR", snap, root)
}

func (c *config) runOne(t Task, rep int, arm, order string) Row {
	row := Row{Tag: c.tag, Task: t.ID, Stratum: t.Stratum, Rep: rep, Arm: arm, Order: order, Model: c.model, Started: time.Now().UTC().Format(time.RFC3339)}
	row.Claude, row.Devmap = c.versions(arm)
	row.LoadAvg = loadAvg()
	row.PromptSuffix = c.promptSuffix
	sha, err := c.checkPin(arm)
	row.DevmapSHA = sha
	if err != nil {
		row.Halt = err.Error()
		return row
	}
	if gb, err := freeGB(c.bench); err != nil || gb < c.minFreeGB {
		row.Halt = fmt.Sprintf("disk: %.1f GiB free, floor %.0f GiB (%v)", gb, c.minFreeGB, err)
		return row
	}
	root, err := c.restore(t, arm)
	if err != nil {
		row.Invalid = "restore: " + err.Error()
		return row
	}
	if c.overlay != "" {
		row.Overlay = filepath.Base(c.overlay)
		if err := applyOverlay(c.overlay, root, t.Repo); err != nil {
			row.Invalid = "overlay: " + err.Error()
			return row
		}
	}
	dir := filepath.Join(c.results(), "raw")
	_ = os.MkdirAll(dir, 0o755)
	base := filepath.Join(dir, fmt.Sprintf("%s.%d.%s", t.ID, rep, arm))
	t0 := time.Now()
	prompt := t.PromptForArm(arm)
	if c.promptSuffix != "" {
		prompt += "\n\n" + c.promptSuffix
	}
	lerr := c.claudeRun(filepath.Join(root, t.Repo), filepath.Join(root, "home"), filepath.Join(root, "tmp"), arm, prompt, base+".jsonl", base+".stderr", c.model, c.wall)
	row.WallS = time.Since(t0).Seconds()
	if lerr != nil {
		row.LaunchErr = tail(lerr.Error(), 500)
	}
	f, err := os.Open(base + ".jsonl")
	if err != nil {
		row.Invalid = "no transcript: " + err.Error()
		return row
	}
	row.Metrics = ParseStream(f)
	f.Close()
	if _, err := c.checkPin(arm); err != nil {
		row.Invalid = "changed during the run: " + err.Error()
		row.Halt = row.Invalid
		return row
	}
	switch {
	case !row.Metrics.SawResult && strings.Contains(row.LaunchErr, "wall-clock bound"):
		// The agent ran out of time. That is the agent's failure, so the run
		// stays in the pass rate as a fail; its usage is unknown, so it is
		// censored out of the token and cost means (and counted there).
		row.Valid, row.Censored = true, true
		row.Grade = Grade{Detail: "wall bound reached before a result event"}
		return row
	case !row.Metrics.SawResult:
		row.Invalid = "no result event"
		return row
	case c.answerLeak(row.Metrics.ToolInputs) != "":
		row.Invalid = "answer leak: a tool input reached " + c.answerLeak(row.Metrics.ToolInputs)
		return row
	case isRawControl(arm) && row.Metrics.DevmapShell > 0:
		row.Invalid = fmt.Sprintf("control leak: %d shell command(s) named a DevCouncil binary", row.Metrics.DevmapShell)
		return row
	case isRawControl(arm) && len(row.Metrics.MCPServers) > 0:
		row.Invalid = "control leak: MCP servers connected: " + strings.Join(row.Metrics.MCPServers, ",")
		return row
	case apiFailure(row.Metrics):
		row.Invalid = "provider error: " + tail(row.Metrics.FinalText, 200)
		return row
	}
	row.Valid = true
	if treated(arm) {
		row.Exercise = "exercised"
		if row.Metrics.MCPCalls == 0 && row.Metrics.DevmapShell == 0 {
			row.Exercise = "not exercised: no DevCouncil call"
		}
		if !hasDevmapServer(row.Metrics.MCPServers) {
			row.Exercise = "devmap MCP server not connected: " + strings.Join(row.Metrics.MCPServers, ",")
		}
	}
	row.Grade = c.grade(t, root, row.Metrics.FinalText)
	if isNativeLoop(arm) {
		vt0 := time.Now()
		v := c.runNativeVerify(t, root, arm)
		row.WallS += time.Since(vt0).Seconds()
		classifyArmBOutcome(&row, v)
	}
	return row
}

func isRegularFile(p string) bool {
	if p == "" {
		return false
	}
	info, err := os.Stat(p)
	return err == nil && !info.IsDir()
}

func runStaticBinary(ctx context.Context, cmd *exec.Cmd, resolvedPath, dir string, env []string, stdin io.Reader) (string, string, int, error) {
	cmd.Path = filepath.Clean(resolvedPath)
	cmd.Err = nil
	cmd.Dir = dir
	cmd.Env = env
	if stdin != nil {
		cmd.Stdin = stdin
	}
	var stdout, stderr strings.Builder
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr := cmd.Run()
	exitCode := 0
	if runErr != nil {
		var ee *exec.ExitError
		if errors.As(runErr, &ee) {
			exitCode = ee.ExitCode()
		} else {
			exitCode = -1
		}
	}
	return stdout.String(), stderr.String(), exitCode, runErr
}

func workspaceDiff(ctx context.Context, repoDir string) (string, error) {
	cmd := exec.CommandContext(ctx, "git", "diff", "HEAD")
	cmd.Dir = repoDir
	var stdout, stderr strings.Builder
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		return "", fmt.Errorf("git diff HEAD: %v: %s", err, strings.TrimSpace(stderr.String()))
	}
	return stdout.String(), nil
}

func combineVerifyResults(results ...VerifyResult) VerifyResult {
	if len(results) == 0 {
		return VerifyResult{Verdict: "error", FatalCrash: true, Detail: "no verification stage ran"}
	}
	if len(results) == 1 {
		return results[0]
	}
	rank := map[string]int{"passed": 0, "incomplete": 1, "blocked": 2, "error": 3}
	worst := results[0]
	var tools, details []string
	for _, r := range results {
		if r.Tool != "" {
			tools = append(tools, r.Tool)
		}
		if r.Detail != "" {
			details = append(details, fmt.Sprintf("[%s] %s", r.Tool, r.Detail))
		}
		if r.FatalCrash || rank[r.Verdict] > rank[worst.Verdict] {
			worst = r
		}
	}
	worst.Tool = strings.Join(tools, "+")
	if len(details) > 0 {
		worst.Detail = tail(strings.Join(details, "\n"), 1000)
	}
	return worst
}

// runNativeVerify runs DevCouncil's native verification binaries (dcverify and,
// when present, devcouncil) on the Arm B workspace. It never invokes the
// retired Python CLI. Any fatal CLI crash or unexpected exit-code failure
// returns Verdict="error" and FatalCrash=true.
func (c *config) runNativeVerify(t Task, root, arm string) VerifyResult {
	env, err := c.armEnv(arm, filepath.Join(root, "home"), filepath.Join(root, "tmp"))
	if err != nil {
		return VerifyResult{Verdict: "error", FatalCrash: true, Tool: "armEnv", Detail: err.Error()}
	}
	repoDir := filepath.Join(root, t.Repo)
	ctx, cancel := context.WithTimeout(context.Background(), c.testWall)
	defer cancel()

	hasDCVerify := isRegularFile(c.dcverifyBin)
	hasDevcouncil := isRegularFile(c.devcouncilBin)
	if !hasDCVerify && !hasDevcouncil {
		return VerifyResult{
			Verdict:    "error",
			FatalCrash: true,
			ExitCode:   127,
			Tool:       "dcverify/devcouncil",
			Detail:     fmt.Sprintf("native verifier binary missing (dcverify=%q devcouncil=%q)", c.dcverifyBin, c.devcouncilBin),
		}
	}

	var results []VerifyResult
	if hasDevcouncil && (!hasDCVerify || fileExists(filepath.Join(repoDir, ".devcouncil"))) {
		cmd := exec.CommandContext(ctx, "devcouncil", "verify", t.ID, "--json")
		stdout, stderr, exitCode, runErr := runStaticBinary(ctx, cmd, c.devcouncilBin, repoDir, env, nil)
		results = append(results, parseVerifyOutput("devcouncil verify", stdout, stderr, exitCode, runErr))
	}
	if hasDCVerify {
		diff, diffErr := workspaceDiff(ctx, repoDir)
		if diffErr != nil {
			results = append(results, VerifyResult{
				Verdict:    "error",
				FatalCrash: true,
				ExitCode:   -1,
				Tool:       "dcverify",
				Detail:     diffErr.Error(),
			})
		} else {
			cmd := exec.CommandContext(ctx, "dcverify", "check")
			stdout, stderr, exitCode, runErr := runStaticBinary(ctx, cmd, c.dcverifyBin, repoDir, env, strings.NewReader(diff))
			results = append(results, parseVerifyOutput("dcverify", stdout, stderr, exitCode, runErr))
		}
	}
	return combineVerifyResults(results...)
}

func hasDevmapServer(s []string) bool {
	for _, x := range s {
		if strings.Contains(x, "devmap") && strings.HasSuffix(x, ":connected") {
			return true
		}
	}
	return false
}

// apiFailure separates a provider fault (overload, auth, network) from an
// agent that tried and failed; only the latter is the agent's result.
func apiFailure(m RunMetrics) bool {
	if !m.IsError {
		return false
	}
	t := strings.ToLower(m.FinalText)
	for _, s := range []string{"api error", "overloaded", "rate limit", "authentication", "credit balance", "connection error"} {
		if strings.Contains(t, s) {
			return true
		}
	}
	return false
}

func (c *config) grade(t Task, root, answer string) Grade {
	switch {
	case t.Kind == "edit":
		return c.gradeEdit(t, root)
	case t.Callers != nil:
		return GradeCallers(answer, t.Callers)
	default:
		return GradeFacts(answer, t.Facts)
	}
}

// gradeEdit grades only the agent's source changes: test files the agent
// added or edited are discarded, the hidden tests are laid over the tree, and
// the task's test command decides.
func (c *config) gradeEdit(t Task, root string) Grade {
	repo := filepath.Join(root, t.Repo)
	st, err := output(repo, nil, "git", "status", "--porcelain", "--untracked-files=all")
	if err != nil {
		return Grade{Detail: "grade: " + err.Error()}
	}
	for _, l := range strings.Split(st, "\n") {
		if len(l) < 4 {
			continue
		}
		p := strings.TrimSpace(l[3:])
		if !isTestPath("/"+p) && !strings.HasSuffix(p, "_test.go") {
			continue
		}
		if strings.HasPrefix(l, "??") {
			_ = os.RemoveAll(filepath.Join(repo, p))
		} else {
			_ = run(repo, nil, "git", "checkout", "--", p)
		}
	}
	for _, p := range t.HiddenTests {
		b, err := os.ReadFile(filepath.Join(c.hidden(t.ID), p))
		if err != nil {
			return Grade{Detail: "hidden test missing: " + err.Error()}
		}
		dst := filepath.Join(repo, p)
		_ = os.MkdirAll(filepath.Dir(dst), 0o755)
		if err := os.WriteFile(dst, b, 0o644); err != nil {
			return Grade{Detail: err.Error()}
		}
	}
	ok, out := c.testCmd(t, root)
	g := Grade{Pass: ok, Detail: tail(out, 1500)}
	if ok {
		g.Score = 1
	}
	return g
}

func (c *config) testCmd(t Task, root string) (bool, string) {
	env, err := c.armEnv(ArmV, filepath.Join(root, "home"), filepath.Join(root, "tmp"))
	if err != nil {
		return false, err.Error()
	}
	ctx, cancel := context.WithTimeout(context.Background(), c.testWall)
	defer cancel()
	cmd := exec.CommandContext(ctx, t.TestCmd[0], t.TestCmd[1:]...)
	// The test command resolves its tool from the arm's PATH, not the operator's.
	if p, ok := lookIn(env, t.TestCmd[0]); ok {
		cmd.Path = p
	}
	cmd.Dir = filepath.Join(root, t.Repo, t.TestDir)
	cmd.Env = env
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Cancel = func() error { return syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL) }
	cmd.WaitDelay = 10 * time.Second
	out, err := cmd.CombinedOutput()
	if ctx.Err() != nil {
		return false, "test wall bound reached\n" + string(out)
	}
	return err == nil, string(out)
}

func lookIn(env []string, name string) (string, bool) {
	for _, kv := range env {
		if strings.HasPrefix(kv, "PATH=") {
			for _, d := range strings.Split(kv[5:], ":") {
				p := filepath.Join(d, name)
				if fileExists(p) {
					return p, true
				}
			}
		}
	}
	return "", false
}

// --- ledger and budget ---

type ledgerEntry struct {
	Tag  string  `json:"tag"`
	Run  string  `json:"run"`
	Cost float64 `json:"cost_usd"`
}

func (c *config) spent() (float64, []float64, error) {
	f, err := os.Open(c.ledger())
	if errors.Is(err, os.ErrNotExist) {
		return 0, nil, nil
	}
	if err != nil {
		return 0, nil, err
	}
	defer f.Close()
	var sum float64
	var all []float64
	sc := bufio.NewScanner(f)
	for sc.Scan() {
		var e ledgerEntry
		if err := json.Unmarshal(sc.Bytes(), &e); err != nil {
			return 0, nil, fmt.Errorf("ledger: %w", err)
		}
		sum += e.Cost
		all = append(all, e.Cost)
	}
	return sum, all, sc.Err()
}

var ledgerMu sync.Mutex

func (c *config) charge(run string, cost float64) error {
	ledgerMu.Lock()
	defer ledgerMu.Unlock()
	f, err := os.OpenFile(c.ledger(), os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		return err
	}
	defer f.Close()
	b, _ := json.Marshal(ledgerEntry{Tag: c.tag, Run: run, Cost: cost})
	_, err = f.Write(append(b, '\n'))
	return err
}

// --- the study ---

type unit struct {
	task  Task
	rep   int
	order string
}

// schedule gives every (task, rep) an arm order. Orders are the permutations
// of the arms, taken in turn per task (offset by the task's index), so with
// reps equal to the number of permutations every task runs every order exactly
// once and each arm holds each position equally often.
// schedule orders the units. Each task's arm order is a cyclic rotation of
// the arms, offset by task and rep, so over any run of len(arms) reps every
// arm holds every position once for every task (a Latin square). Taking
// permutations in turn balanced positions only for three arms.
func schedule(tasks []Task, reps int, arms string) []unit {
	n := len(arms)
	var us []unit
	for r := 0; r < reps; r++ {
		for i, t := range tasks {
			k := (i + r) % max(1, n)
			us = append(us, unit{t, r, arms[k:] + arms[:k]})
		}
	}
	return us
}

func cmdRun(c *config) error {
	if err := c.validateRunConfig(); err != nil {
		return err
	}
	tasks, err := c.loadTasks()
	if err != nil {
		return err
	}
	if err := os.MkdirAll(c.results(), 0o755); err != nil {
		return err
	}
	done := c.doneRuns()
	out, err := os.OpenFile(filepath.Join(c.results(), "runs.jsonl"), os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		return err
	}
	defer out.Close()
	var mu sync.Mutex
	var stop error
	sem := make(chan struct{}, max(1, c.jobs))
	var wg sync.WaitGroup
	// Every rep of a task restores into the same work directory (the sealed
	// index records that absolute root), so two units of one task must never
	// overlap; the lock serialises them.
	taskLocks := map[string]*sync.Mutex{}
	for _, t := range tasks {
		taskLocks[t.ID] = &sync.Mutex{}
	}
	for _, u := range schedule(tasks, c.reps, strings.Join(c.armList(), "")) {
		mu.Lock()
		halted := stop != nil
		mu.Unlock()
		if halted {
			break
		}
		sem <- struct{}{}
		wg.Add(1)
		go func(u unit) {
			defer wg.Done()
			defer func() { <-sem }()
			taskLocks[u.task.ID].Lock()
			defer taskLocks[u.task.ID].Unlock()
			for _, arm := range strings.Split(u.order, "") {
				key := fmt.Sprintf("%s.%d.%s", u.task.ID, u.rep, arm)
				if done[key] {
					continue
				}
				// Budget: refuse a run the remaining cap cannot cover at the
				// per-run ceiling, so the cap is never crossed.
				ledgerMu.Lock()
				sum, _, err := c.spent()
				ledgerMu.Unlock()
				if err == nil && sum+c.runCapUSD > c.capUSD {
					err = fmt.Errorf("budget: spent $%.2f of $%.2f; a run may cost up to $%.2f", sum, c.capUSD, c.runCapUSD)
				}
				if err != nil {
					mu.Lock()
					stop = err
					mu.Unlock()
					return
				}
				mu.Lock()
				halted := stop != nil
				mu.Unlock()
				if halted {
					return
				}
				row := c.runOne(u.task, u.rep, arm, u.order)
				if row.Halt != "" {
					mu.Lock()
					stop = errors.New(row.Halt)
					mu.Unlock()
					if row.WallS == 0 {
						return // refused before launch: not recorded, not charged
					}
				}
				cost := row.Metrics.CostUSD
				if !row.Metrics.SawResult && row.WallS > 0 {
					cost = c.runCapUSD // unknown spend is charged at its ceiling
				}
				if err := c.charge(key, cost); err != nil {
					mu.Lock()
					stop = err
					mu.Unlock()
					return
				}
				b, _ := json.Marshal(row)
				mu.Lock()
				_, _ = out.Write(append(b, '\n'))
				fmt.Printf("%-28s rep %d %s  valid=%-5v pass=%-5v $%.3f tok=%d turns=%d mcp=%d %s %s\n",
					u.task.ID, u.rep, arm, row.Valid, row.Grade.Pass, row.Metrics.CostUSD, row.Metrics.TotalTokens, row.Metrics.Turns, row.Metrics.MCPCalls, row.Exercise, row.Invalid)
				mu.Unlock()
			}
		}(u)
	}
	wg.Wait()
	sum, _, _ := c.spent()
	fmt.Printf("ledger: $%.2f of $%.2f\n", sum, c.capUSD)
	return stop
}

// doneRuns lets an interrupted study resume without re-running (or
// re-paying for) a run already recorded under this tag.
// A valid row is done; an invalid one (provider error, leak, no result) is
// retried, at most twice in all, and the retry appends a new row.
func (c *config) doneRuns() map[string]bool {
	done := map[string]bool{}
	tries := map[string]int{}
	for _, r := range c.rows() {
		k := fmt.Sprintf("%s.%d.%s", r.Task, r.Rep, r.Arm)
		tries[k]++
		if r.Valid || tries[k] >= 2 {
			done[k] = true
		}
	}
	return done
}

func (c *config) rows() []Row {
	f, err := os.Open(filepath.Join(c.results(), "runs.jsonl"))
	if err != nil {
		return nil
	}
	defer f.Close()
	var rows []Row
	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 1<<20), 64<<20)
	for sc.Scan() {
		var r Row
		if json.Unmarshal(sc.Bytes(), &r) == nil {
			rows = append(rows, r)
		}
	}
	if err := sc.Err(); err != nil {
		// A partial read would re-run (and re-pay for) recorded runs and
		// analyse a subset as if it were the study: stop instead.
		fmt.Fprintf(os.Stderr, "runs.jsonl: read failed after %d rows: %v\n", len(rows), err)
		os.Exit(1)
	}
	sort.SliceStable(rows, func(i, j int) bool { return rows[i].Task < rows[j].Task })
	return rows
}
