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

// Arms. V is vanilla Claude Code. The others install DevCouncil:
//   - D and E: the quickstart install (devmap build --manifest --guides;
//     devmap integrate claude);
//   - P and F: the quickstart plus the Dev Map Claude plugin (MCP, skills and
//     hooks), installed through Claude Code's own plugin CLI.
//
// D and P use the base build of devmap; E, F and G the agent build: the same
// commit plus the agent-surface changes. G additionally enables the
// experimental graph-guided context packer (`DEVMAP_EXP_CONTEXT_PACK=1`) on
// top of F's plugin setup for paired comparison against F (`devmap ask`) and
// V (vanilla). Each arm's snapshot, bin directory, pin check, leak check and
// install steps use that arm's own binary.
const (
	ArmV = "V"
	ArmD = "D"
	ArmP = "P"
	ArmE = "E"
	ArmF = "F"
	ArmG = "G"
	// ArmR is the preregistered discovery arm: DevMap (with devmap ask /
	// devmap_ask_evidence) plus dcgrep rank indexed and on PATH, with no
	// prompt-suffix hacks.
	ArmR = "R"
)

// AllArms is every arm, in canonical order.
const AllArms = ArmV + ArmD + ArmP + ArmE + ArmF + ArmG + ArmR

// authorOwnedRepos are the author's own repositories, excluded from
// third-party generalization headline metrics.
var authorOwnedRepos = map[string]bool{
	"DevCouncil": true,
	"Manvi":      true,
	"GitPulse":   true,
	"gusset":     true,
	"Jarvis":     true,
}

func isThirdPartyRepo(repo string) bool { return !authorOwnedRepos[repo] }

// treated reports an arm with DevCouncil installed.
func treated(arm string) bool { return arm != ArmV }

// plugin reports an arm that installs the Dev Map Claude plugin.
func plugin(arm string) bool { return arm == ArmP || arm == ArmF || arm == ArmG }

// agentBuild reports an arm that installs the agent build of devmap.
func agentBuild(arm string) bool { return arm == ArmE || arm == ArmF || arm == ArmG || arm == ArmR }

// contextPackEnabled reports an arm that opts into the experimental
// `devmap_context_pack` MCP tool and `devmap context-pack` CLI command.
func contextPackEnabled(arm string) bool { return arm == ArmG }

// retrievalArm reports an arm that also indexes and exposes dcgrep rank.
func retrievalArm(arm string) bool { return arm == ArmR }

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
	bench     string // work root, outside every repository so no parent CLAUDE.md is read
	devtools  string // where the pinned source repositories live
	tasksFile string
	claudeBin string
	baseBin   string // devmap built from the base commit, for arms D and P
	baseSHA   string // its sha256; a run refuses any other
	agentBin  string // devmap built from the base commit plus the agent-surface changes (E, F, R)
	agentSHA  string
	dcgrepBin string  // dcgrep binary for ArmR (discovery arm)
	dcgrepSHA string  // optional sha256 pin for dcgrepBin
	minFreeGB float64 // a run refuses to start below this much free disk
	// promptSuffix, when set, is appended to every task prompt of the tag.
	// It exists for labelled probes (a "directed" arm) and is recorded per
	// row; the preregistered arms run with it empty.
	promptSuffix string
	// overlay, when set, is a directory laid over each restored tree before
	// the run (labelled diagnostics only; recorded per row). A path segment
	// @REPO@ is replaced by the task's repository; a file named X.@delete
	// removes X.
	overlay                string
	acctBin                string
	model                  string
	tag                    string
	reps                   int
	capUSD                 float64
	runCapUSD              float64
	jobs                   int
	times                  int
	force                  bool
	arms                   string
	wall                   time.Duration
	testWall               time.Duration
	only                   []string
	ergonomicsCLI          string // optional path to unified ergonomics CLI binary
	ergonomicsJSON         string // optional pre-computed ergonomics JSON report to merge
	ergonomicsBaselineArm  string // optional baseline arm label for paired ergonomics comparison
	ergonomicsCandidateArm string // optional candidate arm label for paired ergonomics comparison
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
		baseBin:   filepath.Join(home, ".local", "share", "dc-agent-bench", "bin", "devmap-base-c6cc7c78"),
		baseSHA:   "271d47c71180c0454517f26fb2de6745a81398ad6208ce85b62dcdbdf2c34176",
		agentBin:  filepath.Join(home, ".local", "share", "dc-agent-bench", "bin", "devmap-agent-c6cc7c78"),
		agentSHA:  "8d1a832cc156b431511a44c65f4207312cb0dc13d041c400e1c4a222b0b015d8",
		minFreeGB: 20,
		acctBin:   filepath.Join(home, ".local", "bin", "anthropic-account"),
		model:     "claude-sonnet-5-5",
		reps:      6,
		capUSD:    75,
		runCapUSD: 4,
		jobs:      1,
		times:     3,
		wall:      25 * time.Minute,
		testWall:  10 * time.Minute,
	}
}

func (c *config) bind(fs *flag.FlagSet) {
	fs.StringVar(&c.bench, "bench", c.bench, "work root")
	fs.StringVar(&c.devtools, "devtools", c.devtools, "directory holding the source repositories")
	fs.StringVar(&c.tasksFile, "task-file", c.tasksFile, "tasks.json")
	fs.StringVar(&c.claudeBin, "claude", c.claudeBin, "Claude Code binary")
	fs.StringVar(&c.baseBin, "devmap-base", c.baseBin, "base devmap build, installed into arms D and P")
	fs.StringVar(&c.baseSHA, "devmap-base-sha256", c.baseSHA, "sha256 the base build must have")
	fs.StringVar(&c.agentBin, "devmap-agent", c.agentBin, "agent devmap build, installed into arms E, F and R")
	fs.StringVar(&c.agentSHA, "devmap-agent-sha256", c.agentSHA, "sha256 the agent build must have")
	fs.StringVar(&c.dcgrepBin, "dcgrep", c.dcgrepBin, "dcgrep binary, installed into arm R (discovery)")
	fs.StringVar(&c.dcgrepSHA, "dcgrep-sha256", c.dcgrepSHA, "optional sha256 the dcgrep binary must have")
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
	fs.StringVar(&c.arms, "arms", AllArms, "which arms to prepare, smoke or run (any of V, D, P, E, F, G, R)")
	fs.DurationVar(&c.wall, "wall", c.wall, "wall-clock bound per agent run")
	fs.DurationVar(&c.testWall, "test-wall", c.testWall, "wall-clock bound per hidden-test run")
	fs.StringVar(&c.ergonomicsCLI, "ergonomics-cli", "", "optional path to unified ergonomics CLI binary to score raw transcripts")
	fs.StringVar(&c.ergonomicsJSON, "ergonomics-json", "", "optional path to pre-computed ergonomics JSON report to merge into summary")
	fs.StringVar(&c.ergonomicsBaselineArm, "ergonomics-baseline-arm", "", "optional baseline arm label for paired ergonomics comparison")
	fs.StringVar(&c.ergonomicsCandidateArm, "ergonomics-candidate-arm", "", "optional candidate arm label for paired ergonomics comparison")
}

func (c *config) loadTasks() ([]Task, error) {
	b, err := os.ReadFile(c.tasksFile)
	if err != nil {
		return nil, err
	}
	var doc struct {
		Pins     map[string]string `json:"pins"`
		RepoURLs map[string]string `json:"repo_urls,omitempty"`
		Tasks    []Task            `json:"tasks"`
	}
	if err := json.Unmarshal(b, &doc); err != nil {
		return nil, fmt.Errorf("%s: %w", c.tasksFile, err)
	}
	if err := c.checkPins(doc.Pins, doc.RepoURLs); err != nil {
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
// When a repository is absent from c.devtools and repoURLs names its remote,
// checkPins fetches the pinned commit from that URL into c.pristine(repo).
func (c *config) checkPins(pins, repoURLs map[string]string) error {
	for repo, want := range pins {
		dir := c.pristine(repo)
		if _, err := os.Stat(dir); err != nil {
			local := filepath.Join(c.devtools, repo)
			if _, lerr := os.Stat(local); lerr == nil {
				if err := run("", nil, "git", "clone", "-q", "--shared", "--no-checkout", local, dir); err != nil {
					return err
				}
			} else if url := repoURLs[repo]; url != "" {
				if err := os.MkdirAll(filepath.Dir(dir), 0o755); err != nil {
					return err
				}
				if err := run("", nil, "git", "clone", "-q", "--no-checkout", url, dir); err != nil {
					return fmt.Errorf("clone %s (%s): %w", repo, url, err)
				}
				if err := run(dir, nil, "git", "cat-file", "-e", want+"^{commit}"); err != nil {
					if ferr := run(dir, nil, "git", "fetch", "-q", "origin", want); ferr != nil {
						return fmt.Errorf("fetch %s %s: %w", repo, want, ferr)
					}
				}
			} else {
				return fmt.Errorf("missing local repo %s and no repo_urls entry for %s", local, repo)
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
	var out []string
	for _, a := range strings.Split(AllArms, "") {
		if c.arms == "" || strings.Contains(c.arms, a) {
			out = append(out, a)
		}
	}
	return out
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
