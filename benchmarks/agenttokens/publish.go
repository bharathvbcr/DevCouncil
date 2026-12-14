package main

import (
	"bytes"
	"encoding/json/v2"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
)

var (
	foreignHomeRe  = regexp.MustCompile(`(?:/Users|/home)/[A-Za-z0-9._-]+(?:/|["'\s,\])}]|$)`)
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
	if err := validateTag(c.tag); err != nil {
		return err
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
	for i, r := range rows {
		sanitized[i] = sanitizeRow(r, home, c.bench, c.devtools)
	}
	if err := regradeAnswers(c, sanitized, tasks); err != nil {
		return err
	}
	var jsonl bytes.Buffer
	for i, sr := range sanitized {
		sr = sanitizeRow(sr, home, c.bench, c.devtools)
		sanitized[i] = sr
		b, err := json.Marshal(sr)
		if err != nil {
			return fmt.Errorf("marshal row %s.%d.%s: %w", sr.Task, sr.Rep, sr.Arm, err)
		}
		if reason := findSensitiveData(string(b), home); reason != "" {
			return fmt.Errorf("row %s rep %d arm %s rejected: %s", sr.Task, sr.Rep, sr.Arm, reason)
		}
		jsonl.Write(b)
		jsonl.WriteByte('\n')
	}
	s := buildSummary(c.tag, sanitized, tasks)
	s.SpentUSD = sumRowCost(sanitized)
	s.SpentSource = "tag rows"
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
	if err := ensureSafeDir(dst); err != nil {
		return err
	}
	if err := writeFileNoFollowAtomic(dst, "runs.jsonl", jsonl.Bytes()); err != nil {
		return err
	}
	if err := writeFileNoFollowAtomic(dst, "summary.json", summaryJSON); err != nil {
		return err
	}
	return writeFileNoFollowAtomic(dst, "REPORT.md", []byte(md))
}

// ensureSafeDir creates dir if absent and rejects any symlink at dir or its
// immediate parent so writes cannot be redirected outside the results tree.
func ensureSafeDir(dir string) error {
	for _, p := range []string{filepath.Dir(dir), dir} {
		fi, err := os.Lstat(p)
		if err == nil {
			if fi.Mode()&os.ModeSymlink != 0 {
				return fmt.Errorf("refusing to write through symlink %s", p)
			}
			if !fi.IsDir() {
				return fmt.Errorf("%s is not a directory", p)
			}
		} else if !os.IsNotExist(err) {
			return err
		}
	}
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	fi, err := os.Lstat(dir)
	if err != nil {
		return err
	}
	if fi.Mode()&os.ModeSymlink != 0 {
		return fmt.Errorf("refusing to write through symlink %s", dir)
	}
	return nil
}

// writeFileNoFollowAtomic writes data to dir/name via a temporary file and
// rename, refusing symlinked directories or destination files.
func writeFileNoFollowAtomic(dir, name string, data []byte) error {
	target := filepath.Join(dir, name)
	if fi, err := os.Lstat(target); err == nil {
		if fi.Mode()&os.ModeSymlink != 0 {
			return fmt.Errorf("refusing to overwrite symlink %s", target)
		}
	} else if !os.IsNotExist(err) {
		return err
	}
	tmp, err := os.CreateTemp(dir, "."+name+".tmp-*")
	if err != nil {
		return err
	}
	tmpPath := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpPath)
		}
	}()
	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Chmod(0o644); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpPath, target); err != nil {
		return err
	}
	cleanup = false
	return nil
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
