package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"
)

func main() {
	if len(os.Args) < 2 {
		usage()
		os.Exit(2)
	}
	var err error
	switch os.Args[1] {
	case "validate":
		err = cmdValidate(os.Args[2:])
	case "run":
		err = cmdRun(os.Args[2:])
	case "replay":
		err = cmdReplay(os.Args[2:])
	default:
		usage()
		os.Exit(2)
	}
	if err != nil {
		fmt.Fprintf(os.Stderr, "prgate-eval: %v\n", err)
		os.Exit(1)
	}
}

func usage() {
	fmt.Fprintln(os.Stderr, `Usage:
  prgate-eval validate -corpus corpus.json
  prgate-eval run -corpus corpus.json -repos DevCouncil=/path,GitPulse=/path,Portfolio-VBCR=/path \
                  -devcouncil /bin/devcouncil -devmap /bin/devmap -dcverify /bin/dcverify \
                  [-dcredact /bin/dcredact] -out ../results/prgate/<run-id>
  prgate-eval replay -fixtures testdata/fixtures`)
}

func cmdValidate(args []string) error {
	fs := flag.NewFlagSet("validate", flag.ContinueOnError)
	corpusPath := fs.String("corpus", "corpus.json", "path to corpus manifest JSON")
	if err := fs.Parse(args); err != nil {
		return err
	}
	m, err := LoadCorpus(*corpusPath)
	if err != nil {
		return err
	}
	repos := map[string]int{}
	ciMissed := 0
	for _, e := range m.Entries {
		repos[e.Repo]++
		if e.IsCIMissedDefect() {
			ciMissed++
		}
	}
	fmt.Printf("valid corpus %s (%s): %d entries across %d repos (%d CI-missed defects)\n",
		m.Version, m.Schema, len(m.Entries), len(repos), ciMissed)
	return nil
}

func cmdRun(args []string) error {
	fs := flag.NewFlagSet("run", flag.ContinueOnError)
	corpusPath := fs.String("corpus", "corpus.json", "path to corpus manifest JSON")
	reposFlag := fs.String("repos", "", "comma-separated repo=path mappings (e.g. DevCouncil=/app/DevCouncil,...)")
	devcouncilBin := fs.String("devcouncil", "", "path to native devcouncil binary")
	devmapBin := fs.String("devmap", "", "path to native devmap binary")
	dcverifyBin := fs.String("dcverify", "", "path to native dcverify binary")
	dcredactBin := fs.String("dcredact", "", "optional path to native dcredact binary")
	outDir := fs.String("out", "", "output directory for summary.json, measurements.jsonl, REPORT.md")
	runID := fs.String("run-id", time.Now().UTC().Format("20060102-150405Z"), "run identifier")
	timeout := fs.Duration("timeout", 2*time.Minute, "per-PR evaluation timeout")
	buildIndex := fs.Bool("build-index", true, "run devmap build before blast")
	llmMode := fs.String("llm-mode", "offline-stochastic", "vanilla LLM mode: api or offline-stochastic")
	llmEndpoint := fs.String("llm-endpoint", "https://openrouter.ai/api/v1/chat/completions", "OpenAI-compatible endpoint for --llm-mode=api")
	llmModel := fs.String("llm-model", "anthropic/claude-haiku-4.5", "model name for --llm-mode=api")
	llmRepeats := fs.Int("llm-repeats", 3, "number of stochastic repeats per corpus item (minimum 3)")
	llmMaxCost := fs.Float64("llm-max-cost-usd", 0.05, "per-PR max cost budget in USD for vanilla LLM baseline")
	saveFixturesDir := fs.String("save-fixtures-dir", "", "optional directory to save a pinned subset of raw pr-gate JSON fixtures")
	fixtureLimit := fs.Int("fixture-limit", 12, "max number of raw fixtures to save when -save-fixtures-dir is set")
	if err := fs.Parse(args); err != nil {
		return err
	}

	if *devcouncilBin == "" || *devmapBin == "" || *dcverifyBin == "" || *outDir == "" {
		return fmt.Errorf("-devcouncil, -devmap, -dcverify, and -out are required")
	}
	if *llmRepeats < 3 {
		return fmt.Errorf("-llm-repeats must be >= 3 (got %d)", *llmRepeats)
	}

	repoMap, err := parseRepoMap(*reposFlag)
	if err != nil {
		return err
	}

	corpus, err := LoadCorpus(*corpusPath)
	if err != nil {
		return err
	}

	// Group entries by repository so we prepare one scratch clone per repo and
	// evaluate commits in chronological-friendly order with a warm incremental DevMap store.
	byRepo := make(map[string][]CorpusEntry)
	repoCounts := make(map[string]int)
	langCounts := make(map[string]int)
	cleanPRs, defectivePRs, ciMissed := 0, 0, 0
	for _, e := range corpus.Entries {
		byRepo[e.Repo] = append(byRepo[e.Repo], e)
		repoCounts[e.Repo]++
		langCounts[e.Language]++
		if e.DefectLabel == "clean" {
			cleanPRs++
		} else {
			defectivePRs++
			if e.IsCIMissedDefect() {
				ciMissed++
			}
		}
	}
	repos := make([]string, 0, len(byRepo))
	for r := range byRepo {
		if _, ok := repoMap[r]; !ok {
			return fmt.Errorf("missing -repos mapping for repository %q", r)
		}
		repos = append(repos, r)
	}
	sort.Strings(repos)

	tempRoot, err := os.MkdirTemp("", "prgate-eval-*")
	if err != nil {
		return fmt.Errorf("create temp workspace: %w", err)
	}
	defer os.RemoveAll(tempRoot)

	cfg := PRGateRunnerConfig{
		DevcouncilBin:  *devcouncilBin,
		DevmapBin:      *devmapBin,
		DCVerifyBin:    *dcverifyBin,
		DCRedactBin:    *dcredactBin,
		Timeout:        *timeout,
		BuildIndex:     *buildIndex,
		SaveFixtureDir: *saveFixturesDir,
		FixtureLimit:   *fixtureLimit,
	}
	llmCfg := VanillaLLMConfig{
		Mode:       *llmMode,
		Endpoint:   *llmEndpoint,
		Model:      *llmModel,
		APIKey:     os.Getenv("OPENROUTER_API_KEY"),
		Timeout:    *timeout,
		MaxCostUSD: *llmMaxCost,
		Repeats:    *llmRepeats,
	}

	if cfg.SaveFixtureDir != "" {
		if err := os.MkdirAll(cfg.SaveFixtureDir, 0o755); err != nil {
			return fmt.Errorf("mkdir fixtures dir: %w", err)
		}
	}

	ctx := context.Background()
	type repoResult struct {
		prGateMs   []Measurement
		ciLinterMs []Measurement
		llmMs      []Measurement
		allMs      []Measurement
		fixtures   []ReplayFixture
		err        error
	}
	resultsByRepo := make([]repoResult, len(repos))
	var wg sync.WaitGroup

	for ri, repo := range repos {
		wg.Add(1)
		go func(ri int, repo string) {
			defer wg.Done()
			fmt.Printf("[%s] preparing scratch clone from %s...\n", repo, repoMap[repo])
			ws, err := PrepareWorkspace(repo, repoMap[repo], tempRoot)
			if err != nil {
				resultsByRepo[ri].err = err
				return
			}
			// Order entries chronologically by git commit timestamp so incremental
			// `devmap build` only re-indexes the small delta between neighboring commits.
			entries := append([]CorpusEntry(nil), byRepo[repo]...)
			ws.SortEntriesChronologically(entries)
			if cfg.BuildIndex && len(entries) > 0 {
				if err := ws.Checkout(entries[0].HeadSHA); err == nil {
					fmt.Printf("[%s] warming initial devmap index at %s...\n", repo, entries[0].HeadSHA[:10])
					if wErr := ws.WarmIndex(ctx, cfg.DevmapBin, 6*time.Minute); wErr != nil {
						fmt.Printf("[%s] warm index warning (continuing): %v\n", repo, wErr)
					} else {
						fmt.Printf("[%s] warm index ready\n", repo)
					}
				}
			}

			var res repoResult
			savedForRepo := 0
			maxPerRepo := cfg.FixtureLimit / len(repos)
			if maxPerRepo < 1 {
				maxPerRepo = 1
			}

			for idx, entry := range entries {
				if err := ws.Checkout(entry.HeadSHA); err != nil {
					resultsByRepo[ri].err = err
					return
				}
				diffText, _ := ws.Diff(entry.BaseSHA, entry.HeadSHA, 256*1024)
				changedFiles, _ := ws.ChangedFiles(entry.BaseSHA, entry.HeadSHA)

				// 1. PR Gate (deterministic native binaries)
				pgM, rawJSON := RunPRGate(ctx, ws, entry, cfg)
				res.prGateMs = append(res.prGateMs, pgM)
				res.allMs = append(res.allMs, pgM)

				if cfg.SaveFixtureDir != "" && savedForRepo < maxPerRepo && len(rawJSON) > 0 {
					if _, pErr := ParsePRGateJSON(rawJSON); pErr == nil {
						savedForRepo++
						rawName := entry.ID + ".prgate.json"
						if err := os.WriteFile(filepath.Join(cfg.SaveFixtureDir, rawName), rawJSON, 0o644); err != nil {
							resultsByRepo[ri].err = err
							return
						}
						res.fixtures = append(res.fixtures, ReplayFixture{
							Entry:            entry,
							PRGateJSONFile:   rawName,
							ExpectedOutcome:  pgM.Outcome,
							ExpectedExitCode: pgM.ExitCode,
							ExpectedBlocking: pgM.BlockingFindings,
							ExpectedDegraded: pgM.DegradedCodes,
						})
					}
				}

				// 2. Standard CI static linters baseline
				ciM := RunCILinter(ctx, ws, entry, diffText, changedFiles, *timeout)
				res.ciLinterMs = append(res.ciLinterMs, ciM)
				res.allMs = append(res.allMs, ciM)

				// 3. Vanilla LLM diff reviewer baseline (repeated >= 3 times)
				for r := 1; r <= llmCfg.Repeats; r++ {
					lm := RunVanillaLLM(ctx, entry, diffText, r, llmCfg)
					res.llmMs = append(res.llmMs, lm)
					res.allMs = append(res.allMs, lm)
				}

				if (idx+1)%3 == 0 || idx+1 == len(entries) {
					fmt.Printf("[%s] %d/%d done (last: %s outcome=%s blocking=%d degraded=%d %.2fs)\n",
						repo, idx+1, len(entries), entry.ID, pgM.Outcome, pgM.BlockingFindings, len(pgM.DegradedCodes), pgM.LatencySeconds)
				}
			}
			resultsByRepo[ri] = res
		}(ri, repo)
	}
	wg.Wait()

	var prGateMs, ciLinterMs, llmMs, allMs []Measurement
	var savedFixtures []ReplayFixture
	for _, r := range resultsByRepo {
		if r.err != nil {
			return r.err
		}
		prGateMs = append(prGateMs, r.prGateMs...)
		ciLinterMs = append(ciLinterMs, r.ciLinterMs...)
		llmMs = append(llmMs, r.llmMs...)
		allMs = append(allMs, r.allMs...)
		savedFixtures = append(savedFixtures, r.fixtures...)
	}

	if cfg.SaveFixtureDir != "" && len(savedFixtures) > 0 {
		idxBytes, err := json.MarshalIndent(savedFixtures, "", "  ")
		if err != nil {
			return err
		}
		idxBytes = append(idxBytes, '\n')
		if err := os.WriteFile(filepath.Join(cfg.SaveFixtureDir, "index.json"), idxBytes, 0o644); err != nil {
			return err
		}
	}

	prGateScore := ScoreArm("pr_gate", prGateMs)
	ciLinterScore := ScoreArm("ci_linter", ciLinterMs)
	llmScore, llmStochastic := ScoreStochasticArm("vanilla_llm", llmMs)
	degradedBD := ComputeDegradedBreakdown(prGateMs)
	falsification := EvaluateFalsification(prGateScore, llmStochastic.F1.Median)

	summary := EvalSummary{
		Schema:               SummarySchemaVersion,
		RunID:                *runID,
		GeneratedAt:          time.Now().UTC().Format(time.RFC3339),
		CorpusSchema:         corpus.Schema,
		CorpusVersion:        corpus.Version,
		CorpusSize:           len(corpus.Entries),
		Repositories:         repos,
		RepoCounts:           repoCounts,
		LanguageCounts:       langCounts,
		CleanPRs:             cleanPRs,
		DefectivePRs:         defectivePRs,
		CIMissedDefects:      ciMissed,
		PRGate:               prGateScore,
		CILinter:             ciLinterScore,
		VanillaLLM:           llmScore,
		VanillaLLMStochastic: llmStochastic,
		DegradedBreakdown:    degradedBD,
		Falsification:        falsification,
		Provenance: map[string]string{
			"pr_gate_mode":       "enforce (unmodified evaluate.go and stub_ast.rs)",
			"build_index":        fmt.Sprintf("%t", cfg.BuildIndex),
			"llm_baseline_mode":  llmScore.ModeNote,
			"llm_repeats":        fmt.Sprintf("%d", llmCfg.Repeats),
			"per_pr_timeout":     cfg.Timeout.String(),
			"fail_closed_policy": "OutcomeError and DegradedItem verdicts are counted in false-block and degraded rates and never credited as defect detections.",
		},
	}

	if err := WriteResults(*outDir, summary, allMs); err != nil {
		return err
	}
	fmt.Printf("wrote results to %s (falsification=%s, pr_gate F1=%.3f, false_block+degraded=%.1f%%, ci_missed_recall=%.1f%%)\n",
		*outDir, summary.Falsification.Status, summary.PRGate.F1, summary.PRGate.FalseBlockPlusDegradedRate*100, summary.PRGate.CIMissedRecall*100)
	return nil
}

// ReplayFixture holds one pinned real PR Gate JSON output for offline CI replay.
type ReplayFixture struct {
	Entry            CorpusEntry `json:"entry"`
	PRGateJSONFile   string      `json:"prgate_json_file"`
	ExpectedOutcome  string      `json:"expected_outcome"`
	ExpectedExitCode int         `json:"expected_exit_code"`
	ExpectedBlocking int         `json:"expected_blocking"`
	ExpectedDegraded []string    `json:"expected_degraded,omitempty"`
}

func cmdReplay(args []string) error {
	fs := flag.NewFlagSet("replay", flag.ContinueOnError)
	fixturesDir := fs.String("fixtures", "testdata/fixtures", "directory containing pinned PR Gate replay fixtures")
	if err := fs.Parse(args); err != nil {
		return err
	}
	n, err := ReplayFixtures(*fixturesDir)
	if err != nil {
		return err
	}
	fmt.Printf("replayed %d pinned PR Gate fixtures cleanly (offline)\n", n)
	return nil
}

// ReplayFixtures deterministically replays pinned real `devcouncil.pr_gate/v1` JSON outputs
// through the harness parser and scorer without live network calls or external clones.
func ReplayFixtures(dir string) (int, error) {
	rawIdx, err := os.ReadFile(filepath.Join(dir, "index.json"))
	if err != nil {
		return 0, fmt.Errorf("read fixture index: %w", err)
	}
	var fixtures []ReplayFixture
	if err := json.Unmarshal(rawIdx, &fixtures); err != nil {
		return 0, fmt.Errorf("parse fixture index: %w", err)
	}
	if len(fixtures) == 0 {
		return 0, fmt.Errorf("fixture index is empty")
	}

	var ms []Measurement
	for _, fx := range fixtures {
		raw, err := os.ReadFile(filepath.Join(dir, fx.PRGateJSONFile))
		if err != nil {
			return 0, fmt.Errorf("read fixture %s: %w", fx.PRGateJSONFile, err)
		}
		rep, err := ParsePRGateJSON(raw)
		if err != nil {
			return 0, fmt.Errorf("parse fixture %s: %w", fx.PRGateJSONFile, err)
		}
		m := ApplyPRGateReport(Measurement{
			ID:             fx.Entry.ID,
			Repo:           fx.Entry.Repo,
			Language:       fx.Entry.Language,
			BaseSHA:        fx.Entry.BaseSHA,
			HeadSHA:        fx.Entry.HeadSHA,
			DefectLabel:    fx.Entry.DefectLabel,
			DefectCategory: fx.Entry.DefectCategory,
			CIPassStatus:   fx.Entry.CIPassStatus,
			Arm:            "pr_gate",
			Repeat:         1,
		}, rep, rep.ExitCode)
		if m.Outcome != fx.ExpectedOutcome || m.ExitCode != fx.ExpectedExitCode || m.BlockingFindings != fx.ExpectedBlocking {
			return 0, fmt.Errorf("fixture %s mismatch: got (%s, exit=%d, blocking=%d), want (%s, exit=%d, blocking=%d)",
				fx.Entry.ID, m.Outcome, m.ExitCode, m.BlockingFindings, fx.ExpectedOutcome, fx.ExpectedExitCode, fx.ExpectedBlocking)
		}
		ms = append(ms, m)
	}

	_ = ScoreArm("pr_gate", ms)
	_ = ComputeDegradedBreakdown(ms)
	return len(fixtures), nil
}

func parseRepoMap(raw string) (map[string]string, error) {
	out := make(map[string]string)
	for _, part := range strings.Split(raw, ",") {
		part = strings.TrimSpace(part)
		if part == "" {
			continue
		}
		kv := strings.SplitN(part, "=", 2)
		if len(kv) != 2 || strings.TrimSpace(kv[0]) == "" || strings.TrimSpace(kv[1]) == "" {
			return nil, fmt.Errorf("invalid -repos entry %q (want Repo=/path)", part)
		}
		out[strings.TrimSpace(kv[0])] = strings.TrimSpace(kv[1])
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("-repos is required")
	}
	return out, nil
}
