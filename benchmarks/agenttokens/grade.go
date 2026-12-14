package main

import (
	"fmt"
	"path"
	"regexp"
	"strings"
)

// Task is one benchmark task. Kind "edit" is graded by hidden tests; kind
// "nav" by its callers key or facts.
type Task struct {
	ID        string `json:"id"`
	Repo      string `json:"repo"`
	Kind      string `json:"kind"`
	Stratum   string `json:"stratum"`
	Prompt    string `json:"prompt"`
	FixCommit string `json:"fix_commit,omitempty"`
	// HiddenTests are repo-relative test files taken from the pinned commit
	// and kept outside the agent's tree until grading.
	HiddenTests []string `json:"hidden_tests,omitempty"`
	// TestCmd runs in TestDir (repo-relative) and must exit 0 for a pass.
	TestCmd []string          `json:"test_cmd,omitempty"`
	TestDir string            `json:"test_dir,omitempty"`
	TestEnv map[string]string `json:"test_env,omitempty"`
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

// CallersKey is the verified set of direct, non-test callers (or two-hop
// callers when the prompt asks for depth 2). Each entry is matched by function
// name and by file path, because names such as Run or resolve are too generic
// to grade alone.
type CallersKey struct {
	Key          []Caller `json:"key"`
	MinRecall    float64  `json:"min_recall"`
	MinPrecision float64  `json:"min_precision,omitempty"`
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

// Grade is the outcome of one graded run.
type Grade struct {
	Pass      bool    `json:"pass"`
	Score     float64 `json:"score"`
	Recall    float64 `json:"recall,omitempty"`
	Precision float64 `json:"precision,omitempty"`
	Detail    string  `json:"detail"`
}

var callerLine = regexp.MustCompile(`(?m)^\s*[-*]?\s*\x60?CALLER\x60?\s+\x60?([^\s\x60]+)\x60?\s+\x60?([^\s\x60]+)\x60?`)

// GradeCallers scores an answer against the key. A reported caller counts
// only when both its name and its file match one key entry. When MinPrecision
// is > 0 (for ambiguous-method and multi-hop keys where naive grep yields
// false positives), precision over unique reported callers must also meet
// MinPrecision.
func GradeCallers(answer string, k *CallersKey) Grade {
	got := callerLine.FindAllStringSubmatch(answer, -1)
	hit := make([]bool, len(k.Key))
	seenExtra := map[string]bool{}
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
			ek := name + " " + file
			if !seenExtra[ek] {
				seenExtra[ek] = true
				extra = append(extra, g[1]+" "+g[2])
			}
		}
	}
	n := 0
	for _, h := range hit {
		if h {
			n++
		}
	}
	var recall float64
	if len(k.Key) > 0 {
		recall = float64(n) / float64(len(k.Key))
	}
	reported := n + len(extra)
	var precision float64
	if reported > 0 {
		precision = float64(n) / float64(reported)
	}
	pass := recall >= k.MinRecall && (k.MinPrecision <= 0 || precision >= k.MinPrecision)
	detail := fmt.Sprintf("recall %d/%d, %d line(s) not in key: %s", n, len(k.Key), len(extra), strings.Join(extra, "; "))
	if k.MinPrecision > 0 {
		detail = fmt.Sprintf("recall %d/%d (%.2f), precision %d/%d (%.2f), %d line(s) not in key: %s",
			n, len(k.Key), recall, n, reported, precision, len(extra), strings.Join(extra, "; "))
	}
	return Grade{
		Pass:      pass,
		Score:     recall,
		Recall:    recall,
		Precision: precision,
		Detail:    detail,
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
