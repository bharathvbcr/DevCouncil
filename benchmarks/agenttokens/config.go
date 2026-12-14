package main

import (
	"encoding/json/v2"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"
)

// Arms.
//
// Token-study arms (V/D/P/E/F):
//   - V: vanilla Claude Code.
//   - D and E: the quickstart install (devmap build --manifest --guides;
//     devmap integrate claude).
//   - P and F: the quickstart plus the Dev Map Claude plugin (MCP, skills and
//     hooks), installed through Claude Code's own plugin CLI.
//
// D and P use the base build of devmap; E and F the agent build: the same
// commit plus the agent-surface changes.
//
// Effectiveness A/B/C arms (A/B/C), invoking only shipped native Go/Rust
// binaries (never the retired Python CLI):
//   - A: raw agent with terse prompt (baseline control, no DevCouncil).
//   - B: native DevCouncil loop (devmap + devcouncil verify + dcverify).
//   - C: raw agent with elaborated prompt control (no DevCouncil).
const (
	ArmV = "V"
	ArmD = "D"
	ArmP = "P"
	ArmE = "E"
	ArmF = "F"

	ArmA = "A"
	ArmB = "B"
	ArmC = "C"
)

// AllArms is every token-study arm, in canonical order.
const AllArms = ArmV + ArmD + ArmP + ArmE + ArmF

// ABCArms is the paired native effectiveness study arm set, in canonical order.
const ABCArms = ArmA + ArmB + ArmC

// ValidArms is every recognized arm across both study modes, in canonical order.
const ValidArms = AllArms + ABCArms

// MinPublishableReps is the minimum repeats per task required for any
// publishable campaign so variance and paired confidence intervals are valid.
const MinPublishableReps = 3

// isRawControl reports an arm that runs the raw coding agent without any
// DevCouncil binary or MCP server (V, A, C).
func isRawControl(arm string) bool { return arm == ArmV || arm == ArmA || arm == ArmC }

// treated reports an arm with DevCouncil installed.
func treated(arm string) bool { return !isRawControl(arm) }

// isNativeLoop reports Arm B (native devmap + devcouncil verify + dcverify).
func isNativeLoop(arm string) bool { return arm == ArmB }

// isElaborated reports Arm C (raw agent with elaborated prompt control).
func isElaborated(arm string) bool { return arm == ArmC }

// plugin reports an arm that installs the Dev Map Claude plugin.
func plugin(arm string) bool { return arm == ArmP || arm == ArmF }

// agentBuild reports an arm that installs the agent build of devmap.
func agentBuild(arm string) bool { return arm == ArmE || arm == ArmF || arm == ArmB }

// binFor is the devmap binary an arm installs and runs ("" for V).
func (c *config) binFor(arm string) string {
	switch {
	case !treated(arm):
		return ""
	case agentBuild(arm):
		return c.agentBin
	default:
		return c.baseBin
	}
}

// shaFor is the sha256 an arm's binary must have ("" for V).
func (c *config) shaFor(arm string) string {
	switch {
	case !treated(arm):
		return ""
	case agentBuild(arm):
		return c.agentSHA
	default:
		return c.baseSHA
	}
}

type config struct {
	bench         string // work root, outside every repository so no parent CLAUDE.md is read
	devtools      string // where the pinned source repositories live
	tasksFile     string
	claudeBin     string
	baseBin       string // devmap built from the base commit, for arms D and P
	baseSHA       string // its sha256; a run refuses any other
	agentBin      string // devmap built from the base commit plus the agent-surface changes (E, F, B)
	agentSHA      string
	devcouncilBin string  // native Go devcouncil binary for Arm B verification
	dcverifyBin   string  // native Rust dcverify binary for Arm B verification
	publishable   bool    // enforce -reps >= 3 for publishable campaigns
	minFreeGB     float64 // a run refuses to start below this much free disk
	// promptSuffix, when set, is appended to every task prompt of the tag.
	// It exists for labelled probes (a "directed" arm) and is recorded per
	// row; the preregistered arms run with it empty.
	promptSuffix string
	// overlay, when set, is a directory laid over each restored tree before
	// the run (labelled diagnostics only; recorded per row). A path segment
	// @REPO@ is replaced by the task's repository; a file named X.@delete
	// removes X.
	overlay   string
	acctBin   string
	model     string
	tag       string
	reps      int
	capUSD    float64
	runCapUSD float64
	jobs      int
	times     int
	force     bool
	arms      string
	wall      time.Duration
	testWall  time.Duration
	only      []string
}

func defaultConfig() *config {
	home, _ := os.UserHomeDir()
	here, _ := os.Getwd()
	return &config{
		// Not under ~/Library/Caches: on 2026-11-29, while the host's disk was
		// critical, a cache sweep deleted that whole directory (sealed trees,
		// hidden tests, transcripts and the ledger) in the middle of a run.
		bench:     filepath.Join(home, ".local", "share", "dc-agent-bench"),
		devtools:  filepath.Join(home, "Code", "devtools"),
		tasksFile: filepath.Join(here, "tasks.json"),
		claudeBin: filepath.Join(home, ".local", "share", "claude", "versions", "2.1.332"),
		// Both builds are commit c6cc7c78 (store schema 29), built the same way
		// (release profile with lto=false, codegen-units=16, so each arm's
		// binary differs only by the agent-surface changes). Built 2026-11-29
		// into the bench's own bin directory, never the operator's install.
		baseBin:       filepath.Join(home, ".local", "share", "dc-agent-bench", "bin", "devmap-base-c6cc7c78"),
		baseSHA:       "271d47c71180c0454517f26fb2de6745a81398ad6208ce85b62dcdbdf2c34176",
		agentBin:      filepath.Join(home, ".local", "share", "dc-agent-bench", "bin", "devmap-agent-c6cc7c78"),
		agentSHA:      "8d1a832cc156b431511a44c65f4207312cb0dc13d041c400e1c4a222b0b015d8",
		devcouncilBin: filepath.Join(home, ".local", "bin", "devcouncil"),
		dcverifyBin:   filepath.Join(home, ".local", "bin", "dcverify"),
		publishable:   true,
		minFreeGB:     20,
		acctBin:       filepath.Join(home, ".local", "bin", "anthropic-account"),
		model:         "claude-sonnet-5-5",
		reps:          6,
		capUSD:        75,
		runCapUSD:     4,
		jobs:          1,
		times:         3,
		wall:          25 * time.Minute,
		testWall:      10 * time.Minute,
	}
}

func (c *config) bind(fs *flag.FlagSet) {
	fs.StringVar(&c.bench, "bench", c.bench, "work root")
	fs.StringVar(&c.devtools, "devtools", c.devtools, "directory holding the source repositories")
	fs.StringVar(&c.tasksFile, "task-file", c.tasksFile, "tasks.json")
	fs.StringVar(&c.claudeBin, "claude", c.claudeBin, "Claude Code binary")
	fs.StringVar(&c.baseBin, "devmap-base", c.baseBin, "base devmap build, installed into arms D and P")
	fs.StringVar(&c.baseSHA, "devmap-base-sha256", c.baseSHA, "sha256 the base build must have")
	fs.StringVar(&c.agentBin, "devmap-agent", c.agentBin, "agent devmap build, installed into arms E, F, and B")
	fs.StringVar(&c.agentSHA, "devmap-agent-sha256", c.agentSHA, "sha256 the agent build must have")
	fs.StringVar(&c.devcouncilBin, "devcouncil", c.devcouncilBin, "native Go devcouncil binary for Arm B verification")
	fs.StringVar(&c.dcverifyBin, "dcverify", c.dcverifyBin, "native Rust dcverify binary for Arm B verification")
	fs.BoolVar(&c.publishable, "publishable", c.publishable, "require -reps >= 3 for publishable campaigns (set false only for pilot/smoke)")
	fs.Float64Var(&c.minFreeGB, "min-free-gb", c.minFreeGB, "free disk (GiB) below which no run starts and the study halts")
	fs.StringVar(&c.promptSuffix, "prompt-suffix", "", "text appended to every prompt (labelled probes only; recorded per row)")
	fs.StringVar(&c.overlay, "overlay", "", "directory laid over each restored tree (labelled diagnostics only; recorded per row)")
	fs.StringVar(&c.acctBin, "account", c.acctBin, "anthropic-account binary that injects the API credential")
	fs.StringVar(&c.model, "model", c.model, "model id")
	fs.StringVar(&c.tag, "tag", c.tag, "run tag (results directory name)")
	fs.IntVar(&c.reps, "reps", c.reps, "repetitions per task per arm")
	fs.Float64Var(&c.capUSD, "cap-usd", c.capUSD, "hard cap on cumulative spend across every tag, pilot included")
	fs.Float64Var(&c.runCapUSD, "run-cap-usd", c.runCapUSD, "per-run --max-budget-usd")
	fs.IntVar(&c.jobs, "jobs", c.jobs, "units in flight (each unit runs its two arms in sequence)")
	fs.IntVar(&c.times, "times", c.times, "validate: repetitions of fail-before / pass-after")
	fs.BoolVar(&c.force, "force", c.force, "prepare: rebuild sealed trees")
	fs.StringVar(&c.arms, "arms", AllArms, "which arms to prepare, smoke or run (e.g. VDP, VEF, or A,B,C / ABC)")
	fs.DurationVar(&c.wall, "wall", c.wall, "wall-clock bound per agent run")
	fs.DurationVar(&c.testWall, "test-wall", c.testWall, "wall-clock bound per hidden-test run")
}

func (c *config) loadTasks() ([]Task, error) {
	b, err := os.ReadFile(c.tasksFile)
	if err != nil {
		return nil, err
	}
	var doc struct {
		Pins  map[string]string `json:"pins"`
		Tasks []Task            `json:"tasks"`
	}
	if err := json.Unmarshal(b, &doc); err != nil {
		return nil, fmt.Errorf("%s: %w", c.tasksFile, err)
	}
	if err := c.checkPins(doc.Pins); err != nil {
		return nil, err
	}
	live := doc.Tasks[:0]
	for _, t := range doc.Tasks {
		if t.Dropped == "" {
			live = append(live, t)
		}
	}
	doc.Tasks = live
	if len(c.only) == 0 {
		return doc.Tasks, nil
	}
	want := map[string]bool{}
	for _, id := range c.only {
		want[id] = true
	}
	var out []Task
	for _, t := range doc.Tasks {
		if want[t.ID] {
			out = append(out, t)
			delete(want, t.ID)
		}
	}
	for id := range want {
		return nil, fmt.Errorf("no task %q", id)
	}
	return out, nil
}

// checkPins refuses to run when a pristine clone is not at its pinned commit:
// a task's answer key is only true at the commit it was verified against.
func (c *config) checkPins(pins map[string]string) error {
	for repo, want := range pins {
		dir := c.pristine(repo)
		if _, err := os.Stat(dir); err != nil {
			if err := run("", nil, "git", "clone", "-q", "--shared", "--no-checkout", filepath.Join(c.devtools, repo), dir); err != nil {
				return err
			}
			if err := run(dir, nil, "git", "checkout", "-q", "--detach", want); err != nil {
				return err
			}
		}
		got, err := output(dir, nil, "git", "rev-parse", "HEAD")
		if err != nil {
			return err
		}
		if got != want {
			return fmt.Errorf("pristine %s is at %s, pinned %s", repo, got, want)
		}
	}
	return nil
}

func (c *config) armList() []string {
	spec := strings.TrimSpace(c.arms)
	if spec == "" {
		return strings.Split(AllArms, "")
	}
	want := map[string]bool{}
	for _, tok := range strings.Split(spec, ",") {
		tok = strings.TrimSpace(tok)
		for _, ch := range strings.Split(tok, "") {
			if ch != "" {
				want[ch] = true
			}
		}
	}
	var out []string
	for _, a := range strings.Split(ValidArms, "") {
		if want[a] {
			out = append(out, a)
		}
	}
	return out
}

// isPilotTag reports tags explicitly marked as non-publishable pilot/smoke runs.
func isPilotTag(tag string) bool {
	return tag == "pilot" || tag == "smoke" || strings.HasPrefix(tag, "pilot-") || strings.HasPrefix(tag, "smoke-")
}

// validateRunConfig enforces campaign preconditions before any run starts:
// tag presence, positive spend caps, valid arm selection, and -reps >= 3 for
// any publishable campaign.
func (c *config) validateRunConfig() error {
	if strings.TrimSpace(c.tag) == "" {
		return fmt.Errorf("-tag is required")
	}
	if c.capUSD <= 0 {
		return fmt.Errorf("-cap-usd must be positive (got %.2f)", c.capUSD)
	}
	if c.runCapUSD <= 0 {
		return fmt.Errorf("-run-cap-usd must be positive (got %.2f)", c.runCapUSD)
	}
	arms := c.armList()
	if len(arms) == 0 {
		return fmt.Errorf("no valid arms selected from %q (valid: %s)", c.arms, ValidArms)
	}
	if c.publishable && !isPilotTag(c.tag) && c.reps < MinPublishableReps {
		return fmt.Errorf("publishable campaign %q requires -reps >= %d (got %d); pass -publishable=false or use a pilot tag for exploratory runs", c.tag, MinPublishableReps, c.reps)
	}
	if c.reps < 1 {
		return fmt.Errorf("-reps must be >= 1 (got %d)", c.reps)
	}
	return nil
}

func (c *config) pristine(repo string) string  { return filepath.Join(c.bench, "pristine", repo) }
func (c *config) snap(task, arm string) string { return filepath.Join(c.bench, "snap", task, arm) }

// work is where a run happens: a separate root from the bench data, so no
// relative path from a task tree (../../..) reaches the hidden tests, patches,
// pristine clones, snapshots or results; arms are separate subtrees, so the
// nearest neighbours of a run are other tasks of the same arm.
func (c *config) work(task, arm string) string { return filepath.Join(c.bench+"-work", arm, task) }
func (c *config) hidden(task string) string    { return filepath.Join(c.bench, "hidden", task) }
func (c *config) results() string              { return filepath.Join(c.bench, "results", c.tag) }
func (c *config) ledger() string               { return filepath.Join(c.bench, "ledger.jsonl") }

func run(dir string, env []string, name string, args ...string) error {
	cmd := exec.Command(name, args...)
	cmd.Dir = dir
	if env != nil {
		cmd.Env = env
	}
	out, err := cmd.CombinedOutput()
	if err != nil {
		return fmt.Errorf("%s %v in %s: %w\n%s", name, args, dir, err, tail(string(out), 2000))
	}
	return nil
}

func output(dir string, env []string, name string, args ...string) (string, error) {
	cmd := exec.Command(name, args...)
	cmd.Dir = dir
	if env != nil {
		cmd.Env = env
	}
	out, err := cmd.Output()
	if err != nil {
		return "", fmt.Errorf("%s %v in %s: %w", name, args, dir, err)
	}
	return string(trimNL(out)), nil
}

func trimNL(b []byte) []byte {
	for len(b) > 0 && (b[len(b)-1] == '\n' || b[len(b)-1] == '\r') {
		b = b[:len(b)-1]
	}
	return b
}

func tail(s string, n int) string {
	if len(s) <= n {
		return s
	}
	return "…" + s[len(s)-n:]
}
