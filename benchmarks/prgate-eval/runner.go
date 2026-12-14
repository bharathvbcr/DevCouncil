package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

// PRGateJSON is the subset of `devcouncil.pr_gate/v1` parsed by the evaluation harness.
type PRGateJSON struct {
	Schema    string `json:"schema"`
	Outcome   string `json:"outcome"`
	ExitCode  int    `json:"exit_code"`
	ErrorCode string `json:"error_code,omitempty"`
	Summary   struct {
		ChangedFiles     int `json:"changed_files"`
		BlockingFindings int `json:"blocking_findings"`
		AdvisoryFindings int `json:"advisory_findings"`
		Degraded         int `json:"degraded"`
	} `json:"summary"`
	Degraded []struct {
		Code    string `json:"code"`
		Path    string `json:"path,omitempty"`
		Message string `json:"message"`
	} `json:"degraded"`
}

// PRGateRunnerConfig configures native binary paths and execution budgets.
type PRGateRunnerConfig struct {
	DevcouncilBin  string
	DevmapBin      string
	DCVerifyBin    string
	DCRedactBin    string
	Timeout        time.Duration
	BuildIndex     bool
	SaveFixtureDir string
	FixtureLimit   int
}

// RepoWorkspace manages a disposable scratch clone for one repository so the
// benchmark never mutates a working checkout while reusing an incremental DevMap store.
type RepoWorkspace struct {
	Repo       string
	SourceDir  string
	ScratchDir string
}

// PrepareWorkspace creates a local scratch clone of srcDir inside tempRoot.
func PrepareWorkspace(repo, srcDir, tempRoot string) (*RepoWorkspace, error) {
	scratch := filepath.Join(tempRoot, repo)
	if err := os.RemoveAll(scratch); err != nil {
		return nil, err
	}
	cmd := exec.Command("git", "clone", "--no-hardlinks", srcDir, scratch)
	if out, err := cmd.CombinedOutput(); err != nil {
		return nil, fmt.Errorf("git clone %s -> %s: %w (%s)", srcDir, scratch, err, strings.TrimSpace(string(out)))
	}
	return &RepoWorkspace{
		Repo:       repo,
		SourceDir:  srcDir,
		ScratchDir: scratch,
	}, nil
}

// Checkout detaches the scratch clone at sha cleanly, keeping .devcouncil/codeintel
// intact so DevMap can perform incremental updates across sequential commits.
func (w *RepoWorkspace) Checkout(sha string) error {
	cmd := exec.Command("git", "-C", w.ScratchDir, "checkout", "--force", "--detach", sha)
	if out, err := cmd.CombinedOutput(); err != nil {
		return fmt.Errorf("git checkout %s in %s: %w (%s)", sha, w.Repo, err, strings.TrimSpace(string(out)))
	}
	return nil
}

// WarmIndex builds the initial DevMap index once in the scratch clone so
// subsequent per-PR `devcouncil pr-gate` runs pay incremental refresh cost
// instead of repeatedly timing out on a cold full-repo index.
func (w *RepoWorkspace) WarmIndex(ctx context.Context, devmapBin string, timeout time.Duration) error {
	if devmapBin == "" {
		return nil
	}
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	cmd := exec.CommandContext(runCtx, devmapBin, "--progress", "never", "--json", "build", ".")
	cmd.Dir = w.ScratchDir
	if out, err := cmd.CombinedOutput(); err != nil {
		return fmt.Errorf("warm devmap build in %s: %w (%s)", w.Repo, err, strings.TrimSpace(string(out)))
	}
	return nil
}

// SortEntriesChronologically sorts corpus entries by their head commit timestamp
// ascending so consecutive checkouts have minimal file deltas for incremental indexing.
func (w *RepoWorkspace) SortEntriesChronologically(entries []CorpusEntry) {
	ts := make(map[string]string, len(entries))
	for _, e := range entries {
		out, err := exec.Command("git", "-C", w.ScratchDir, "show", "-s", "--format=%ct", e.HeadSHA).Output()
		if err == nil {
			ts[e.HeadSHA] = strings.TrimSpace(string(out))
		}
	}
	sort.SliceStable(entries, func(i, j int) bool {
		ti, tj := ts[entries[i].HeadSHA], ts[entries[j].HeadSHA]
		if ti != tj {
			return ti < tj
		}
		return entries[i].ID < entries[j].ID
	})
}

// Diff returns the unified git diff for baseSHA..headSHA (bounded to maxBytes).
func (w *RepoWorkspace) Diff(baseSHA, headSHA string, maxBytes int) (string, error) {
	cmd := exec.Command("git", "-C", w.ScratchDir, "diff", "--no-color", baseSHA+".."+headSHA)
	var stdout bytes.Buffer
	cmd.Stdout = &stdout
	if err := cmd.Run(); err != nil {
		return "", fmt.Errorf("git diff %s..%s: %w", baseSHA, headSHA, err)
	}
	data := stdout.Bytes()
	if maxBytes > 0 && len(data) > maxBytes {
		data = data[:maxBytes]
	}
	return string(data), nil
}

// ChangedFiles returns the list of files modified between baseSHA and headSHA.
func (w *RepoWorkspace) ChangedFiles(baseSHA, headSHA string) ([]string, error) {
	cmd := exec.Command("git", "-C", w.ScratchDir, "diff", "--name-only", baseSHA+".."+headSHA)
	out, err := cmd.Output()
	if err != nil {
		return nil, fmt.Errorf("git diff --name-only %s..%s: %w", baseSHA, headSHA, err)
	}
	var files []string
	for _, line := range strings.Split(string(out), "\n") {
		line = strings.TrimSpace(line)
		if line != "" {
			files = append(files, line)
		}
	}
	return files, nil
}

// RunPRGate executes `devcouncil pr-gate --mode enforce --format json` on one corpus entry.
func RunPRGate(ctx context.Context, ws *RepoWorkspace, entry CorpusEntry, cfg PRGateRunnerConfig) (Measurement, []byte) {
	start := time.Now()
	m := Measurement{
		ID:             entry.ID,
		Repo:           entry.Repo,
		Language:       entry.Language,
		BaseSHA:        entry.BaseSHA,
		HeadSHA:        entry.HeadSHA,
		DefectLabel:    entry.DefectLabel,
		DefectCategory: entry.DefectCategory,
		CIPassStatus:   entry.CIPassStatus,
		Arm:            "pr_gate",
		Repeat:         1,
		CostUSD:        0.0,
	}

	timeout := cfg.Timeout
	if timeout <= 0 {
		timeout = 2 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	args := []string{
		"pr-gate",
		"--repo", ws.ScratchDir,
		"--base", entry.BaseSHA,
		"--head", entry.HeadSHA,
		"--mode", "enforce",
		"--format", "json",
		"--devmap", cfg.DevmapBin,
		"--dcverify", cfg.DCVerifyBin,
		fmt.Sprintf("--build-index=%t", cfg.BuildIndex),
		"--timeout", timeout.String(),
	}
	if cfg.DCRedactBin != "" {
		args = append(args, "--dcredact", cfg.DCRedactBin)
	}

	cmd := exec.CommandContext(runCtx, cfg.DevcouncilBin, args...)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr

	err := cmd.Run()
	m.LatencySeconds = time.Since(start).Seconds()

	exitCode := 0
	if err != nil {
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) {
			exitCode = exitErr.ExitCode()
		} else if errors.Is(runCtx.Err(), context.DeadlineExceeded) {
			m.Outcome = "error"
			m.ExitCode = 2
			m.ErrorCode = "harness_timeout"
			m.DegradedCodes = []string{"harness_timeout"}
			return m, nil
		} else {
			m.Outcome = "error"
			m.ExitCode = 2
			m.ErrorCode = "harness_exec_error"
			m.DegradedCodes = []string{"harness_exec_error"}
			return m, nil
		}
	}

	raw := bytes.TrimSpace(stdout.Bytes())
	parsed, parseErr := ParsePRGateJSON(raw)
	if parseErr != nil {
		m.Outcome = "error"
		m.ExitCode = exitCode
		if m.ExitCode == 0 {
			m.ExitCode = 2
		}
		m.ErrorCode = "invalid_prgate_json"
		m.DegradedCodes = []string{"invalid_prgate_json"}
		return m, raw
	}

	m = ApplyPRGateReport(m, parsed, exitCode)
	return m, raw
}

// ParsePRGateJSON decodes a `devcouncil.pr_gate/v1` JSON report.
func ParsePRGateJSON(raw []byte) (PRGateJSON, error) {
	var rep PRGateJSON
	if len(raw) == 0 {
		return rep, fmt.Errorf("empty pr-gate output")
	}
	if err := json.Unmarshal(raw, &rep); err != nil {
		return rep, fmt.Errorf("unmarshal pr-gate JSON: %w", err)
	}
	if rep.Schema != "devcouncil.pr_gate/v1" {
		return rep, fmt.Errorf("unexpected pr-gate schema %q", rep.Schema)
	}
	return rep, nil
}

// ApplyPRGateReport maps a parsed PRGateJSON payload into a fail-closed Measurement.
func ApplyPRGateReport(m Measurement, rep PRGateJSON, exitCode int) Measurement {
	m.Outcome = rep.Outcome
	m.ExitCode = rep.ExitCode
	if m.ExitCode == 0 && exitCode != 0 {
		m.ExitCode = exitCode
	}
	m.ErrorCode = rep.ErrorCode
	m.BlockingFindings = rep.Summary.BlockingFindings
	m.AdvisoryFindings = rep.Summary.AdvisoryFindings

	codeSet := make(map[string]struct{}, len(rep.Degraded))
	for _, d := range rep.Degraded {
		if d.Code != "" {
			codeSet[d.Code] = struct{}{}
		}
	}
	if rep.Outcome == "error" && len(codeSet) == 0 {
		code := rep.ErrorCode
		if code == "" {
			code = "outcome_error"
		}
		codeSet[code] = struct{}{}
	}
	if len(codeSet) > 0 {
		codes := make([]string, 0, len(codeSet))
		for c := range codeSet {
			codes = append(codes, c)
		}
		sort.Strings(codes)
		m.DegradedCodes = codes
	}
	return m
}
