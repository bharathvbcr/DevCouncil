package main

import (
	"bytes"
	"encoding/json/v2"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
)

var (
	foreignHomeRe = regexp.MustCompile(`(?:/Users|/home)/[A-Za-z0-9._-]+(?:/|["'\s,\])}]|$)`)
	secretPatterns = []*regexp.Regexp{
		regexp.MustCompile(`sk-ant-[A-Za-z0-9_-]{10,}`),
		regexp.MustCompile(`sk-proj-[A-Za-z0-9_-]{10,}`),
		regexp.MustCompile(`gh[po]_[A-Za-z0-9]{20,}`),
		regexp.MustCompile(`github_pat_[A-Za-z0-9_]{20,}`),
		regexp.MustCompile(`AKIA[0-9A-Z]{16}`),
		regexp.MustCompile(`-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----`),
		regexp.MustCompile(`(?i)\b(?:ANTHROPIC_API_KEY|ANTHROPIC_AUTH_TOKEN|OPENAI_API_KEY|GEMINI_API_KEY)\s*[:=]\s*[^\s"']{6,}`),
	}
)

// cmdPublish exports a tag's results from the bench directory into
// <publishDir>/<tag>/ (default benchmarks/agenttokens/results/<tag>/),
// stripping local home paths, rejecting rows with credentials or unstripped
// operator home paths, and omitting raw/ transcripts.
func cmdPublish(c *config) error {
	if c.tag == "" {
		return errors.New("-tag is required")
	}
	if strings.ContainsAny(c.tag, `/\`) || strings.Contains(c.tag, "..") {
		return fmt.Errorf("invalid tag %q", c.tag)
	}
	src := filepath.Join(c.results(), "runs.jsonl")
	rows, err := readRows(src)
	if err != nil {
		return fmt.Errorf("read %s: %w", src, err)
	}
	if len(rows) == 0 {
		return fmt.Errorf("no rows under %s", c.results())
	}
	tasks, _, err := c.readTasks()
	if err != nil {
		return err
	}
	home, _ := os.UserHomeDir()
	dst := c.publishedResults()
	if err := exportPublished(c, rows, tasks, home, dst); err != nil {
		return err
	}
	fmt.Printf("published %d row(s) to %s\n", len(rows), dst)
	return nil
}

// exportPublished sanitizes rows, verifies no operator home paths or
// credentials remain, and writes runs.jsonl, summary.json, and REPORT.md to
// dst (omitting raw/ transcripts).
func exportPublished(c *config, rows []Row, tasks []Task, home, dst string) error {
	sanitized := make([]Row, len(rows))
	var jsonl bytes.Buffer
	for i, r := range rows {
		sr := sanitizeRow(r, home, c.bench, c.devtools)
		b, err := json.Marshal(sr)
		if err != nil {
			return fmt.Errorf("marshal row %s.%d.%s: %w", r.Task, r.Rep, r.Arm, err)
		}
		if reason := findSensitiveData(string(b), home); reason != "" {
			return fmt.Errorf("row %s rep %d arm %s rejected: %s", r.Task, r.Rep, r.Arm, reason)
		}
		sanitized[i] = sr
		jsonl.Write(b)
		jsonl.WriteByte('\n')
	}
	if err := regradeAnswers(c, sanitized, tasks); err != nil {
		return err
	}
	s := buildSummary(c.tag, sanitized, tasks)
	s.SpentUSD = sumRowCost(sanitized)
	summaryJSON, err := json.Marshal(s, jsonIndent())
	if err != nil {
		return err
	}
	if reason := findSensitiveData(string(summaryJSON), home); reason != "" {
		return fmt.Errorf("summary.json rejected: %s", reason)
	}
	md := report(s)
	if reason := findSensitiveData(md, home); reason != "" {
		return fmt.Errorf("REPORT.md rejected: %s", reason)
	}
	if err := os.MkdirAll(dst, 0o755); err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(dst, "runs.jsonl"), jsonl.Bytes(), 0o644); err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(dst, "summary.json"), summaryJSON, 0o644); err != nil {
		return err
	}
	return os.WriteFile(filepath.Join(dst, "REPORT.md"), []byte(md), 0o644)
}

func sanitizeRow(r Row, home, bench, devtools string) Row {
	clean := func(s string) string {
		return stripLocalPaths(s, home, bench, devtools)
	}
	r.Invalid = clean(r.Invalid)
	r.Exercise = clean(r.Exercise)
	r.LaunchErr = clean(r.LaunchErr)
	r.Claude = clean(r.Claude)
	r.Devmap = clean(r.Devmap)
	r.PromptSuffix = clean(r.PromptSuffix)
	r.Overlay = clean(r.Overlay)
	r.Grade.Detail = clean(r.Grade.Detail)
	r.Grade.RegressionDetail = clean(r.Grade.RegressionDetail)
	r.Metrics.FinalText = clean(r.Metrics.FinalText)
	r.Metrics.ToolInputs = nil
	if len(r.Metrics.MCPServers) > 0 {
		out := make([]string, len(r.Metrics.MCPServers))
		for i, s := range r.Metrics.MCPServers {
			out[i] = clean(s)
		}
		r.Metrics.MCPServers = out
	}
	return r
}

func stripLocalPaths(s, home, bench, devtools string) string {
	if s == "" {
		return s
	}
	type repl struct {
		from string
		to   string
	}
	var pairs []repl
	add := func(p, to string) {
		p = filepath.Clean(strings.TrimSpace(p))
		if p == "" || p == "." || p == "/" {
			return
		}
		pairs = append(pairs, repl{from: p, to: to})
	}
	if bench != "" {
		add(bench+"-work", "<BENCH_WORK>")
		add(bench, "<BENCH>")
	}
	add(devtools, "<DEVTOOLS>")
	add(home, "<HOME>")
	sort.SliceStable(pairs, func(i, j int) bool { return len(pairs[i].from) > len(pairs[j].from) })
	for _, p := range pairs {
		s = strings.ReplaceAll(s, p.from, p.to)
	}
	return s
}

func findSensitiveData(s, home string) string {
	for _, re := range secretPatterns {
		if re.MatchString(s) {
			return "contains credential or secret material"
		}
	}
	h := filepath.Clean(strings.TrimSpace(home))
	if h != "" && h != "." && h != "/" && strings.Contains(s, h) {
		return "contains operator home path"
	}
	if m := foreignHomeRe.FindString(s); m != "" {
		return fmt.Sprintf("contains operator home path (%s)", strings.TrimRight(m, "\"' \t\n,])}"))
	}
	return ""
}
