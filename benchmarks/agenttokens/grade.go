package main

import (
	"encoding/json/v2"
	"fmt"
	"path"
	"regexp"
	"strings"
)

// Task is one benchmark task. Kind "edit" is graded by hidden tests; kind
// "nav" by its callers key or facts.
type Task struct {
	ID       string `json:"id"`
	Repo     string `json:"repo"`
	Language string `json:"language,omitempty"`
	Kind     string `json:"kind"`
	Stratum  string `json:"stratum"`
	Prompt   string `json:"prompt"`
	// ElaboratedPrompt is used by Arm C (raw agent with elaborated prompt
	// control) to isolate prompt elaboration from DevCouncil's native loop.
	ElaboratedPrompt string `json:"elaborated_prompt,omitempty"`
	FixCommit        string `json:"fix_commit,omitempty"`
	// HiddenTests are repo-relative test files taken from the pinned commit
	// and kept outside the agent's tree until grading.
	HiddenTests []string `json:"hidden_tests,omitempty"`
	// TestCmd runs in TestDir (repo-relative) and must exit 0 for a pass.
	TestCmd []string `json:"test_cmd,omitempty"`
	TestDir string   `json:"test_dir,omitempty"`
	// Siblings are checked out beside the task's repository, as "Repo" (its
	// pinned commit) or "Repo@commit" (the commit the task's repository pins
	// that dependency to), where its replace directives and go.work resolve.
	Siblings []string `json:"siblings,omitempty"`
	// Files are written into the task's repository before its single commit
	// and kept out of git, e.g. the go.work its own tooling would generate.
	Files   map[string]string `json:"files,omitempty"`
	Callers *CallersKey       `json:"callers,omitempty"`
	Facts   []Fact            `json:"facts,omitempty"`
	// Dropped records why a task was removed before measuring; a dropped task
	// is kept in tasks.json as the record and never prepared or run.
	Dropped string `json:"dropped,omitempty"`
	// Tuned marks a task the treatment's wording was tuned on (the
	// 2026-11-29 wording prototype). Its rows are reported apart from the
	// held-out tasks, and a saving is not claimed when the two disagree.
	Tuned bool `json:"tuned,omitempty"`
	// ValidateShim is written into the buggy tree for validation only, when
	// the hidden tests call a function the prompt asks the agent to add: it is
	// the old algorithm under the new name, so fail-before must come from an
	// assertion rather than from the function being absent.
	ValidateShim map[string]string `json:"validate_shim,omitempty"`
	// Order is the preregistered drop order: when the budget projection
	// cannot cover every task, tasks are dropped highest Order first.
	Order int `json:"order"`
}

// CallersKey is the verified set of direct, non-test callers. Each entry is
// matched by function name and by file path, because names such as Run or
// resolve are too generic to grade alone.
type CallersKey struct {
	Key       []Caller `json:"key"`
	MinRecall float64  `json:"min_recall"`
}

type Caller struct {
	Name string `json:"name"`
	Path string `json:"path"`
	// Aliases are other names that identify the same call site's caller,
	// verified from source: the named function nested inside Name that holds
	// the call (a TypeScript "async function drain" inside the exported
	// function). A key entry is hit once, whichever name reports it.
	Aliases []string `json:"aliases,omitempty"`
}

func (c Caller) named(name string) bool {
	if normName(c.Name) == name {
		return true
	}
	for _, a := range c.Aliases {
		if normName(a) == name {
			return true
		}
	}
	return false
}

// Fact passes when every pattern matches the final answer.
type Fact struct {
	All []string `json:"all"`
}

// PromptForArm returns the prompt text for the given arm. Arm C receives the
// elaborated control prompt when provided; all other arms receive the terse
// baseline prompt.
func (t Task) PromptForArm(arm string) string {
	if isElaborated(arm) && strings.TrimSpace(t.ElaboratedPrompt) != "" {
		return t.ElaboratedPrompt
	}
	return t.Prompt
}

// VerifyResult records the outcome of running DevCouncil's native verification
// binaries (devcouncil verify and dcverify) on an Arm B workspace.
type VerifyResult struct {
	Verdict    string `json:"verdict,omitempty"` // "passed", "blocked", "incomplete", "error"
	ExitCode   int    `json:"exit_code,omitempty"`
	FatalCrash bool   `json:"fatal_crash,omitempty"`
	Tool       string `json:"tool,omitempty"`
	Detail     string `json:"detail,omitempty"`
}

var fatalCrashMarkers = []string{
	"traceback (most recent call last)",
	"attributeerror:",
	"optioninfo",
	"panic:",
	"segmentation fault",
	"fatal error:",
	"thread 'main' panicked",
	"stack backtrace:",
	"sigsegv",
}

func hasFatalCrashSignature(text string) bool {
	low := strings.ToLower(text)
	for _, m := range fatalCrashMarkers {
		if strings.Contains(low, m) {
			return true
		}
	}
	return false
}

// parseVerifyOutput classifies stdout/stderr and exit code from native
// devcouncil verify / dcverify into a structured VerifyResult. Any fatal CLI
// crash or unexpected exit-code failure without a structured verdict is marked
// FatalCrash=true and Verdict="error", never a clean pass.
func parseVerifyOutput(tool, stdout, stderr string, exitCode int, runErr error) VerifyResult {
	combined := strings.TrimSpace(stdout + "\n" + stderr)
	v := VerifyResult{
		ExitCode: exitCode,
		Tool:     tool,
		Detail:   tail(combined, 1000),
	}
	if hasFatalCrashSignature(combined) {
		v.Verdict = "error"
		v.FatalCrash = true
		return v
	}
	var payload struct {
		Verdict  string `json:"verdict"`
		Status   string `json:"status"`
		Passed   *bool  `json:"passed"`
		OK       *bool  `json:"ok"`
		Findings []struct {
			Severity string `json:"severity"`
		} `json:"findings"`
	}
	parsedJSON := false
	if s := strings.TrimSpace(stdout); s != "" {
		if json.Unmarshal([]byte(s), &payload) == nil {
			parsedJSON = true
		}
	}
	verdict := strings.ToLower(strings.TrimSpace(payload.Verdict))
	if verdict == "" {
		verdict = strings.ToLower(strings.TrimSpace(payload.Status))
	}
	switch verdict {
	case "passed", "pass", "ok":
		verdict = "passed"
	case "blocked", "fail", "failed", "rejected":
		verdict = "blocked"
	case "incomplete", "inconclusive", "unknown":
		verdict = "incomplete"
	case "error", "crash":
		verdict = "error"
	default:
		if parsedJSON {
			if payload.Passed != nil {
				if *payload.Passed {
					verdict = "passed"
				} else {
					verdict = "blocked"
				}
			} else if payload.OK != nil {
				if *payload.OK {
					hasBlocking := false
					for _, f := range payload.Findings {
						switch strings.ToLower(strings.TrimSpace(f.Severity)) {
						case "blocking", "block", "error", "critical", "high":
							hasBlocking = true
						}
					}
					if hasBlocking {
						verdict = "blocked"
					} else {
						verdict = "passed"
					}
				} else {
					verdict = "blocked"
				}
			}
		}
	}
	// Exit code failure without a recognized blocked/incomplete verdict is a
	// fatal CLI crash/error, never a clean pass.
	if runErr != nil || exitCode != 0 {
		if (verdict == "blocked" || verdict == "incomplete") && exitCode == 1 {
			v.Verdict = verdict
			return v
		}
		v.Verdict = "error"
		v.FatalCrash = true
		return v
	}
	if verdict == "" {
		v.Verdict = "error"
		v.FatalCrash = true
	} else {
		v.Verdict = verdict
		if verdict == "error" {
			v.FatalCrash = true
		}
	}
	return v
}

// classifyArmBOutcome enforces the guardrail that any Arm B run with a fatal
// CLI crash or exit-code failure counts as an invalid/error outcome, never as
// a clean pass.
func classifyArmBOutcome(row *Row, v VerifyResult) {
	row.Verify = &v
	if v.FatalCrash || v.Verdict == "error" {
		row.Valid = false
		row.Grade.Pass = false
		row.Grade.Score = 0
		if row.Invalid == "" {
			row.Invalid = fmt.Sprintf("arm B fatal CLI crash (%s exit=%d): %s", v.Tool, v.ExitCode, tail(v.Detail, 200))
		}
	}
}

// Grade is the outcome of one graded run.
type Grade struct {
	Pass   bool    `json:"pass"`
	Score  float64 `json:"score"`
	Detail string  `json:"detail"`
}

var callerLine = regexp.MustCompile(`(?m)^\s*[-*]?\s*\x60?CALLER\x60?\s+\x60?([^\s\x60]+)\x60?\s+\x60?([^\s\x60]+)\x60?`)

// GradeCallers scores an answer against the key. A reported caller counts
// only when both its name and its file match one key entry; extra lines are
// recorded in Detail but do not fail the run, because the key cannot rule out
// a true caller it missed.
func GradeCallers(answer string, k *CallersKey) Grade {
	got := callerLine.FindAllStringSubmatch(answer, -1)
	hit := make([]bool, len(k.Key))
	var extra []string
	for _, g := range got {
		name, file := normName(g[1]), normPath(g[2])
		matched := false
		for i, c := range k.Key {
			if c.named(name) && pathMatches(file, c.Path) {
				hit[i] = true
				matched = true
			}
		}
		if !matched {
			extra = append(extra, g[1]+" "+g[2])
		}
	}
	n := 0
	for _, h := range hit {
		if h {
			n++
		}
	}
	recall := float64(n) / float64(len(k.Key))
	return Grade{
		Pass:   recall >= k.MinRecall,
		Score:  recall,
		Detail: fmt.Sprintf("recall %d/%d, %d line(s) not in key: %s", n, len(k.Key), len(extra), strings.Join(extra, "; ")),
	}
}

// normName drops a receiver, a package qualifier and call parentheses:
// "(c *Client) runProbe", "Client.runProbe", "proc.GitCommand()" all reduce
// to the bare function name.
func normName(s string) string {
	s = strings.TrimSuffix(strings.TrimSpace(s), "()")
	if i := strings.LastIndexAny(s, ".:"); i >= 0 {
		s = s[i+1:]
	}
	return s
}

func normPath(s string) string {
	s = strings.TrimPrefix(strings.TrimSpace(s), "./")
	if i := strings.Index(s, ":"); i > 0 {
		s = s[:i]
	}
	return path.Clean(s)
}

// pathMatches accepts the key's repo-relative path or any suffix of it that
// keeps the file name, so an answer relative to a sub-module root still counts.
// pathMatches accepts the key's path, a suffix of it that still names a
// directory (a module-relative path), or the key's path under extra leading
// directories (a path reported from the directory above the repository, such
// as "Manvi/manvi/mcp/manager.go"). Each is the same file; the question
// graded is which callers were found, not how the path was rooted.
func pathMatches(got, want string) bool {
	if got == want {
		return true
	}
	if strings.Contains(got, "/") && strings.HasSuffix(want, "/"+got) {
		return true
	}
	return strings.Contains(want, "/") && strings.HasSuffix(got, "/"+want)
}

// GradeFacts passes when every fact's patterns all match.
func GradeFacts(answer string, facts []Fact) Grade {
	ok := 0
	for _, f := range facts {
		all := true
		for _, p := range f.All {
			if !regexp.MustCompile(p).MatchString(answer) {
				all = false
				break
			}
		}
		if all {
			ok++
		}
	}
	return Grade{Pass: ok == len(facts), Score: float64(ok) / float64(len(facts)), Detail: fmt.Sprintf("%d/%d facts", ok, len(facts))}
}
