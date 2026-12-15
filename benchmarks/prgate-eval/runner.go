package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

// loadCorpus reads a JSONL file of labeled PRCase entries.
func loadCorpus(path string) ([]PRCase, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()

	var cases []PRCase
	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 1<<20), 16<<20)
	lineNo := 0
	for sc.Scan() {
		lineNo++
		line := strings.TrimSpace(sc.Text())
		if line == "" {
			continue
		}
		var tc PRCase
		if err := json.Unmarshal([]byte(line), &tc); err != nil {
			return nil, fmt.Errorf("%s:%d: %w", path, lineNo, err)
		}
		if tc.ID == "" || tc.Repo == "" || (tc.Label != "clean" && tc.Label != "defect") {
			return nil, fmt.Errorf("%s:%d: invalid PRCase metadata (id=%q repo=%q label=%q)", path, lineNo, tc.ID, tc.Repo, tc.Label)
		}
		cases = append(cases, tc)
	}
	if err := sc.Err(); err != nil {
		return nil, err
	}
	return cases, nil
}

// runCase materializes a pinned offline git snapshot for tc, generates the
// unified diff between base and head commits, runs dcverify, and maps the
// response through devcouncil pr-gate's fail-closed verdict contract.
func runCase(ctx context.Context, dcverifyBin string, tc PRCase) (PRResult, error) {
	dir, err := os.MkdirTemp("", "prgate-eval-*")
	if err != nil {
		return PRResult{}, err
	}
	defer os.RemoveAll(dir)

	if err := runGit(ctx, dir, "init", "-q", "-b", "main"); err != nil {
		return PRResult{}, fmt.Errorf("%s: git init: %w", tc.ID, err)
	}
	if err := runGit(ctx, dir, "config", "user.name", "prgate-eval"); err != nil {
		return PRResult{}, err
	}
	if err := runGit(ctx, dir, "config", "user.email", "prgate-eval@example.invalid"); err != nil {
		return PRResult{}, err
	}

	if err := writeTree(dir, tc.BaseFiles); err != nil {
		return PRResult{}, fmt.Errorf("%s: write base: %w", tc.ID, err)
	}
	if err := runGit(ctx, dir, "add", "-A"); err != nil {
		return PRResult{}, err
	}
	if err := runGit(ctx, dir, "commit", "-q", "--allow-empty", "-m", "base"); err != nil {
		return PRResult{}, err
	}
	baseSHA, err := gitOutput(ctx, dir, "rev-parse", "HEAD")
	if err != nil {
		return PRResult{}, err
	}

	// Remove tracked base files not present in head_files, then write head_files.
	for rel := range tc.BaseFiles {
		if _, keep := tc.HeadFiles[rel]; !keep {
			_ = os.Remove(filepath.Join(dir, filepath.FromSlash(rel)))
		}
	}
	if err := writeTree(dir, tc.HeadFiles); err != nil {
		return PRResult{}, fmt.Errorf("%s: write head: %w", tc.ID, err)
	}
	if err := runGit(ctx, dir, "add", "-A"); err != nil {
		return PRResult{}, err
	}
	if err := runGit(ctx, dir, "commit", "-q", "--allow-empty", "-m", "head"); err != nil {
		return PRResult{}, err
	}
	headSHA, err := gitOutput(ctx, dir, "rev-parse", "HEAD")
	if err != nil {
		return PRResult{}, err
	}

	diffBytes, err := gitOutputBytes(ctx, dir, "diff", "--unified=3", baseSHA+".."+headSHA)
	if err != nil {
		return PRResult{}, fmt.Errorf("%s: git diff: %w", tc.ID, err)
	}

	start := time.Now()
	cmd := exec.CommandContext(ctx, dcverifyBin, "check", "--root", dir)
	cmd.Stdin = bytes.NewReader(diffBytes)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr := cmd.Run()
	elapsedMS := float64(time.Since(start).Microseconds()) / 1000.0

	var resp CheckResponse
	if err := json.Unmarshal(stdout.Bytes(), &resp); err != nil {
		return PRResult{}, fmt.Errorf("%s: parse dcverify json (err=%v, stderr=%q): %w", tc.ID, runErr, stderr.String(), err)
	}
	if !resp.OK {
		return PRResult{}, fmt.Errorf("%s: dcverify returned ok=false: %s", tc.ID, resp.Error)
	}

	res := PRResult{
		ID:              tc.ID,
		Repo:            tc.Repo,
		Language:        tc.Language,
		Label:           tc.Label,
		DefectClass:     tc.DefectClass,
		GrammarQuirk:    tc.GrammarQuirk,
		StubASTFallback: len(resp.StubASTDegraded) > 0,
		DegradedPaths:   append([]string(nil), resp.StubASTDegraded...),
		LatencyMS:       round2(elapsedMS),
	}

	gateSet := map[string]struct{}{}
	for _, f := range resp.Findings {
		if f.Severity == "blocking" {
			res.BlockingCount++
			gateSet[f.Gate] = struct{}{}
		} else {
			res.AdvisoryCount++
		}
	}
	for g := range gateSet {
		res.BlockingGates = append(res.BlockingGates, g)
	}
	sort.Strings(res.BlockingGates)

	// Fail-closed prgate.Evaluate mapping:
	//   blockingCount > 0        -> OutcomeFailure ("block")
	//   len(degraded) > 0        -> OutcomeError ("degraded", never neutral/pass)
	//   otherwise                -> OutcomeSuccess ("pass")
	switch {
	case res.BlockingCount > 0:
		res.Verdict = "block"
	case len(resp.StubASTDegraded) > 0 || len(resp.BinaryScanDegraded) > 0:
		res.Verdict = "degraded"
	default:
		res.Verdict = "pass"
	}

	return res, nil
}

func writeTree(root string, files map[string]string) error {
	for rel, content := range files {
		full := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			return err
		}
		if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
			return err
		}
	}
	return nil
}

func runGit(ctx context.Context, dir string, args ...string) error {
	cmd := exec.CommandContext(ctx, "git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), "GIT_TERMINAL_PROMPT=0")
	if out, err := cmd.CombinedOutput(); err != nil {
		return fmt.Errorf("git %v: %w (%s)", args, err, strings.TrimSpace(string(out)))
	}
	return nil
}

func gitOutput(ctx context.Context, dir string, args ...string) (string, error) {
	b, err := gitOutputBytes(ctx, dir, args...)
	return strings.TrimSpace(string(b)), err
}

func gitOutputBytes(ctx context.Context, dir string, args ...string) ([]byte, error) {
	cmd := exec.CommandContext(ctx, "git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), "GIT_TERMINAL_PROMPT=0")
	return cmd.Output()
}
