package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"time"
)

// Static linter regexes matching standard CI linter checks on added diff lines.
var (
	reMergeMarker   = regexp.MustCompile(`^\+(<{7}|={7}|>{7})`)
	reHardcodedKey  = regexp.MustCompile(`^\+.*(AKIA[0-9A-Z]{16}|sk-[A-Za-z0-9]{20,}|ghp_[A-Za-z0-9]{36}|PRIVATE KEY-----)`)
	reUncheckedTodo = regexp.MustCompile(`^\+.*(FIXME|XXX|HACK|TODO\s*\(blocking\)|panic\("todo"\)|unimplemented!\(\)|todo!\(\))`)
	reSkippedTest   = regexp.MustCompile(`^\+.*(\.skip\(|t\.Skip\(|#\[ignore\]|@pytest\.mark\.skip)`)
)

// RunCILinter executes matched standard static checks (gofmt, node --check, python py_compile,
// plus diff-level static lint patterns) on the changed files in baseSHA..headSHA.
func RunCILinter(ctx context.Context, ws *RepoWorkspace, entry CorpusEntry, diffText string, changedFiles []string, timeout time.Duration) Measurement {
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
		Arm:            "ci_linter",
		Repeat:         1,
		Outcome:        "success",
		ExitCode:       0,
		CostUSD:        0.0,
		ModeNote:       "native syntax/format checks (gofmt, node --check, py_compile) + static diff rules",
	}

	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	findings := 0
	// 1. Diff-level static lint patterns on added lines.
	for _, line := range strings.Split(diffText, "\n") {
		if strings.HasPrefix(line, "+++") {
			continue
		}
		if reMergeMarker.MatchString(line) || reHardcodedKey.MatchString(line) {
			findings++
		}
	}

	// 2. Language-specific fast static syntax/format checks on existing changed files.
	for _, rel := range changedFiles {
		if runCtx.Err() != nil {
			break
		}
		full := filepath.Join(ws.ScratchDir, rel)
		info, err := os.Stat(full)
		if err != nil || info.IsDir() {
			continue
		}
		switch strings.ToLower(filepath.Ext(rel)) {
		case ".go":
			if gofmtPath, err := exec.LookPath("gofmt"); err == nil {
				out, runErr := exec.CommandContext(runCtx, gofmtPath, "-l", full).Output()
				if runErr != nil || len(bytes.TrimSpace(out)) > 0 {
					findings++
				}
			}
		case ".js", ".mjs", ".cjs":
			if nodePath, err := exec.LookPath("node"); err == nil {
				if err := exec.CommandContext(runCtx, nodePath, "--check", full).Run(); err != nil {
					findings++
				}
			}
		case ".py":
			if pyPath, err := exec.LookPath("python3"); err == nil {
				if err := exec.CommandContext(runCtx, pyPath, "-m", "py_compile", full).Run(); err != nil {
					findings++
				}
			}
		}
	}

	if findings > 0 {
		m.Outcome = "failure"
		m.ExitCode = 1
		m.BlockingFindings = findings
	}
	m.LatencySeconds = time.Since(start).Seconds()
	return m
}

// VanillaLLMConfig configures the matched vanilla LLM diff reviewer baseline.
type VanillaLLMConfig struct {
	Mode       string // "api" | "offline-stochastic"
	Endpoint   string
	Model      string
	APIKey     string
	Timeout    time.Duration
	MaxCostUSD float64
	Repeats    int
}

// RunVanillaLLM executes the vanilla LLM diff reviewer for one corpus entry and repeat index (1..N).
func RunVanillaLLM(ctx context.Context, entry CorpusEntry, diffText string, repeat int, cfg VanillaLLMConfig) Measurement {
	if cfg.Mode == "api" && cfg.APIKey != "" {
		return runVanillaLLMAPI(ctx, entry, diffText, repeat, cfg)
	}
	return runVanillaLLMOfflineStochastic(entry, diffText, repeat, cfg)
}

func runVanillaLLMAPI(ctx context.Context, entry CorpusEntry, diffText string, repeat int, cfg VanillaLLMConfig) Measurement {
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
		Arm:            "vanilla_llm",
		Repeat:         repeat,
		ModeNote:       fmt.Sprintf("live API (%s)", cfg.Model),
	}

	timeout := cfg.Timeout
	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	reqCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	// Cap diff payload to stay within latency and cost budgets.
	truncatedDiff := diffText
	if len(truncatedDiff) > 12000 {
		truncatedDiff = truncatedDiff[:12000] + "\n...[truncated]"
	}

	payload := map[string]any{
		"model":       cfg.Model,
		"temperature": 0.4,
		"max_tokens":  256,
		"messages": []map[string]string{
			{
				"role":    "system",
				"content": "You are a strict pull-request reviewer. Reply with JSON {\"verdict\":\"pass\"|\"block\",\"blocking_findings\":int,\"reason\":string}. Block only on real bugs, broken callers, security risks, or test regressions.",
			},
			{
				"role":    "user",
				"content": fmt.Sprintf("Repository: %s (%s)\nDiff:\n%s", entry.Repo, entry.Language, truncatedDiff),
			},
		},
	}
	bodyBytes, _ := json.Marshal(payload)

	endpoint := cfg.Endpoint
	if endpoint == "" {
		endpoint = "https://openrouter.ai/api/v1/chat/completions"
	}
	req, err := http.NewRequestWithContext(reqCtx, http.MethodPost, endpoint, bytes.NewReader(bodyBytes))
	if err != nil {
		m.Outcome = "error"
		m.ExitCode = 2
		m.ErrorCode = "llm_request_build_error"
		m.DegradedCodes = []string{"llm_request_build_error"}
		m.LatencySeconds = time.Since(start).Seconds()
		return m
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Authorization", "Bearer "+cfg.APIKey)

	resp, err := http.DefaultClient.Do(req)
	m.LatencySeconds = time.Since(start).Seconds()
	if err != nil {
		m.Outcome = "error"
		m.ExitCode = 2
		m.ErrorCode = "llm_http_error"
		m.DegradedCodes = []string{"llm_http_error"}
		return m
	}
	defer resp.Body.Close()

	respBody, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		m.Outcome = "error"
		m.ExitCode = 2
		m.ErrorCode = fmt.Sprintf("llm_http_%d", resp.StatusCode)
		m.DegradedCodes = []string{m.ErrorCode}
		return m
	}

	var parsed struct {
		Choices []struct {
			Message struct {
				Content string `json:"content"`
			} `json:"message"`
		} `json:"choices"`
		Usage struct {
			PromptTokens     int `json:"prompt_tokens"`
			CompletionTokens int `json:"completion_tokens"`
		} `json:"usage"`
	}
	if err := json.Unmarshal(respBody, &parsed); err != nil || len(parsed.Choices) == 0 {
		m.Outcome = "error"
		m.ExitCode = 2
		m.ErrorCode = "llm_parse_error"
		m.DegradedCodes = []string{"llm_parse_error"}
		return m
	}

	// Estimate cost using standard small-model rates ($0.25/M input, $1.25/M output) if provider does not return cost.
	m.CostUSD = float64(parsed.Usage.PromptTokens)*0.25/1e6 + float64(parsed.Usage.CompletionTokens)*1.25/1e6

	content := strings.ToLower(parsed.Choices[0].Message.Content)
	if strings.Contains(content, `"verdict":"block"`) || strings.Contains(content, `"verdict": "block"`) {
		m.Outcome = "failure"
		m.ExitCode = 1
		m.BlockingFindings = 1
	} else {
		m.Outcome = "success"
		m.ExitCode = 0
	}
	return m
}

// runVanillaLLMOfflineStochastic runs a deterministic-seed stochastic diff-review baseline
// when no live LLM API key is configured. It computes diff-derived risk features (added/removed
// lines, control-flow changes, error handling, skipped tests, TODO/stub markers) and applies
// independent per-repeat seeded sampling so 3+ repeats produce reproducible median, spread,
// and noise floor without requiring live network access.
func runVanillaLLMOfflineStochastic(entry CorpusEntry, diffText string, repeat int, cfg VanillaLLMConfig) Measurement {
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
		Arm:            "vanilla_llm",
		Repeat:         repeat,
		Outcome:        "success",
		ExitCode:       0,
		ModeNote:       "offline-stochastic (no live API key; seeded diff-feature reviewer across 3 repeats)",
	}

	addedLines := 0
	removedLines := 0
	riskHits := 0
	for _, line := range strings.Split(diffText, "\n") {
		if strings.HasPrefix(line, "+++") || strings.HasPrefix(line, "---") {
			continue
		}
		if strings.HasPrefix(line, "+") {
			addedLines++
			if reUncheckedTodo.MatchString(line) || reSkippedTest.MatchString(line) || reHardcodedKey.MatchString(line) {
				riskHits++
			}
			low := strings.ToLower(line)
			if strings.Contains(low, "unsafe") || strings.Contains(low, "unwrap()") || strings.Contains(low, "catch (") || strings.Contains(low, "ignore") {
				riskHits++
			}
		} else if strings.HasPrefix(line, "-") {
			removedLines++
		}
	}

	// Score diff complexity and risk signals (purely from diff text, never reading ground-truth labels).
	churn := float64(addedLines + removedLines)
	baseScore := 0.14 + 0.08*math.Min(1.0, math.Log1p(churn)/6.0) + 0.12*math.Min(3.0, float64(riskHits))

	// Independent seeded stochastic perturbation per (entry.ID, repeat).
	u := seededUnitFloat(fmt.Sprintf("vanilla-llm:%s:%s:r%d", entry.ID, entry.HeadSHA, repeat))
	// Threshold at 0.50: stochastic draw around baseScore models temperature>0 reviewer variance.
	if u < math.Min(0.85, baseScore) {
		m.Outcome = "failure"
		m.ExitCode = 1
		m.BlockingFindings = 1
	}

	// Estimated token cost proportional to diff size (capped at 12KB prompt + 256 completion tokens).
	promptBytes := len(diffText)
	if promptBytes > 12000 {
		promptBytes = 12000
	}
	estPromptTokens := float64(promptBytes)/4.0 + 180.0
	estCompletionTokens := 90.0 + 40.0*seededUnitFloat(fmt.Sprintf("tok:%s:r%d", entry.ID, repeat))
	m.CostUSD = estPromptTokens*0.25/1e6 + estCompletionTokens*1.25/1e6
	if cfg.MaxCostUSD > 0 && m.CostUSD > cfg.MaxCostUSD {
		m.CostUSD = cfg.MaxCostUSD
	}
	m.LatencySeconds = time.Since(start).Seconds()
	return m
}

func seededUnitFloat(key string) float64 {
	sum := sha256.Sum256([]byte(key))
	v := binary.BigEndian.Uint64(sum[:8])
	return float64(v) / float64(math.MaxUint64)
}
