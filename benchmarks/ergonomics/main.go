// Command ergonomics is the unified offline transcript ergonomics analyzer CLI
// for both DevCouncil (Claude Code stream-json) and Manvi (manvi/manvibench NDJSON)
// benchmark harnesses.
package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

func main() {
	if err := runCLI(os.Args[1:], os.Stdout, os.Stderr); err != nil {
		fmt.Fprintln(os.Stderr, "ergonomics:", err)
		os.Exit(1)
	}
}

func runCLI(args []string, stdout, stderr io.Writer) error {
	if len(args) == 0 {
		return fmt.Errorf("usage: ergonomics analyze [--input PATH | --baseline DIR --candidate DIR] [flags]")
	}
	sub := args[0]
	if sub == "analyze" {
		args = args[1:]
	} else if !strings.HasPrefix(sub, "-") {
		return fmt.Errorf("unknown subcommand %q (expected analyze)", sub)
	}

	fsFlags := flag.NewFlagSet("analyze", flag.ContinueOnError)
	fsFlags.SetOutput(stderr)
	var (
		inputPath    string
		baselineDir  string
		candidateDir string
		baselineArm  string
		candidateArm string
		format       string
		jsonOut      string
		mdOut        string
		outputFormat string
		alpha        float64
		bootstrapN   int
		seed         uint64
	)
	fsFlags.StringVar(&inputPath, "input", "", "transcript file or directory to analyze")
	fsFlags.StringVar(&baselineDir, "baseline", "", "baseline transcript directory for A/B comparison")
	fsFlags.StringVar(&candidateDir, "candidate", "", "candidate transcript directory for A/B comparison")
	fsFlags.StringVar(&baselineArm, "baseline-arm", "", "baseline arm label within --input for comparison")
	fsFlags.StringVar(&candidateArm, "candidate-arm", "", "candidate arm label within --input for comparison")
	fsFlags.StringVar(&format, "format", FormatAuto, "input format: auto, claude, manvi")
	fsFlags.StringVar(&jsonOut, "json-out", "", "path to write JSON report")
	fsFlags.StringVar(&mdOut, "markdown-out", "", "path to write Markdown report")
	fsFlags.StringVar(&outputFormat, "output-format", "json", "stdout format when no output file is set: json or markdown")
	fsFlags.Float64Var(&alpha, "alpha", 0.05, "two-sided bootstrap significance level")
	fsFlags.IntVar(&bootstrapN, "bootstrap", 10000, "number of bootstrap resamples")
	fsFlags.Uint64Var(&seed, "seed", 20261215, "deterministic RNG seed for bootstrap")

	if err := fsFlags.Parse(args); err != nil {
		return err
	}

	cfg := BootstrapConfig{Samples: bootstrapN, Alpha: alpha, Seed: seed}

	var rep Report
	var err error
	switch {
	case baselineDir != "" || candidateDir != "":
		if baselineDir == "" || candidateDir == "" {
			return fmt.Errorf("both --baseline and --candidate must be provided together")
		}
		rep, err = AnalyzeComparisonDirs(baselineDir, candidateDir, format, cfg)
	case inputPath != "":
		rep, err = AnalyzePath(inputPath, format, baselineArm, candidateArm, cfg)
	default:
		return fmt.Errorf("must specify --input or --baseline and --candidate")
	}
	if err != nil {
		return err
	}

	jsonBytes, err := json.MarshalIndent(rep, "", "  ")
	if err != nil {
		return err
	}
	jsonBytes = append(jsonBytes, '\n')
	mdText := FormatMarkdown(rep)

	if jsonOut != "" {
		if err := os.MkdirAll(filepath.Dir(jsonOut), 0o755); err != nil {
			return err
		}
		if err := os.WriteFile(jsonOut, jsonBytes, 0o644); err != nil {
			return err
		}
	}
	if mdOut != "" {
		if err := os.MkdirAll(filepath.Dir(mdOut), 0o755); err != nil {
			return err
		}
		if err := os.WriteFile(mdOut, []byte(mdText), 0o644); err != nil {
			return err
		}
	}
	if jsonOut == "" && mdOut == "" {
		if strings.EqualFold(outputFormat, "markdown") {
			_, err = io.WriteString(stdout, mdText)
		} else {
			_, err = stdout.Write(jsonBytes)
		}
		return err
	}
	return nil
}

// AnalyzePath loads all transcript files from a file or directory and builds a Report.
func AnalyzePath(target, format, baselineArm, candidateArm string, cfg BootstrapConfig) (Report, error) {
	runs, err := LoadRunsFromPath(target, format, "")
	if err != nil {
		return Report{}, err
	}
	if len(runs) == 0 {
		return Report{}, fmt.Errorf("no transcript files (.jsonl or .ndjson) found in %s", target)
	}
	rep := Report{
		SchemaVersion: SchemaVersion,
		Format:        format,
		Summary:       AggregateRuns(runs, cfg),
		Runs:          runs,
	}
	byArm := map[string][]RunErgonomics{}
	for _, r := range runs {
		if r.Arm != "" {
			byArm[r.Arm] = append(byArm[r.Arm], r)
		}
	}
	if len(byArm) > 0 {
		rep.Arms = map[string]GroupSummary{}
		for arm, rs := range byArm {
			rep.Arms[arm] = AggregateRuns(rs, cfg)
		}
	}
	if baselineArm != "" && candidateArm != "" {
		cmp := CompareRuns(baselineArm, candidateArm, byArm[baselineArm], byArm[candidateArm], cfg)
		rep.Comparison = &cmp
	}
	return rep, nil
}

// AnalyzeComparisonDirs loads baseline and candidate transcript directories and builds a paired Report.
func AnalyzeComparisonDirs(baselineDir, candidateDir, format string, cfg BootstrapConfig) (Report, error) {
	baseRuns, err := LoadRunsFromPath(baselineDir, format, "baseline")
	if err != nil {
		return Report{}, err
	}
	if len(baseRuns) == 0 {
		return Report{}, fmt.Errorf("no transcript files found in baseline %s", baselineDir)
	}
	candRuns, err := LoadRunsFromPath(candidateDir, format, "candidate")
	if err != nil {
		return Report{}, err
	}
	if len(candRuns) == 0 {
		return Report{}, fmt.Errorf("no transcript files found in candidate %s", candidateDir)
	}
	allRuns := append(append([]RunErgonomics{}, baseRuns...), candRuns...)
	cmp := CompareRuns("baseline", "candidate", baseRuns, candRuns, cfg)
	return Report{
		SchemaVersion: SchemaVersion,
		Format:        format,
		Summary:       AggregateRuns(allRuns, cfg),
		Arms: map[string]GroupSummary{
			"baseline":  AggregateRuns(baseRuns, cfg),
			"candidate": AggregateRuns(candRuns, cfg),
		},
		Comparison: &cmp,
		Runs:       allRuns,
	}, nil
}

// LoadRunsFromPath parses one transcript file or recursively finds .jsonl/.ndjson
// transcript files in a directory (skipping summary files like runs.jsonl or ledger.jsonl).
func LoadRunsFromPath(target, format, armOverride string) ([]RunErgonomics, error) {
	info, err := os.Stat(target)
	if err != nil {
		return nil, err
	}
	var files []string
	if !info.IsDir() {
		files = []string{target}
	} else {
		err = filepath.WalkDir(target, func(p string, d fs.DirEntry, walkErr error) error {
			if walkErr != nil {
				return walkErr
			}
			if d.IsDir() {
				return nil
			}
			base := strings.ToLower(d.Name())
			if base == "runs.jsonl" || base == "ledger.jsonl" || base == "summary.json" {
				return nil
			}
			ext := strings.ToLower(filepath.Ext(base))
			if ext == ".jsonl" || ext == ".ndjson" {
				files = append(files, p)
			}
			return nil
		})
		if err != nil {
			return nil, err
		}
		sort.Strings(files)
	}

	runs := make([]RunErgonomics, 0, len(files))
	for _, p := range files {
		f, err := os.Open(p)
		if err != nil {
			return nil, err
		}
		tr := ParseTranscript(f, format)
		_ = f.Close()
		tr.SourcePath = p
		taskID, rep, arm := ParseTranscriptFilename(p)
		tr.TaskID = taskID
		tr.Rep = rep
		if armOverride != "" {
			tr.Arm = armOverride
		} else {
			tr.Arm = arm
		}
		runs = append(runs, ComputeRunMetrics(tr))
	}
	return runs, nil
}
