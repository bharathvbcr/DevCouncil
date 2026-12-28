//go:build !windows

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
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate/pipeline"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

func TestPRGateWarmWorkerHelperProcess(t *testing.T) {
	if os.Getenv("GO_WANT_PRGATE_WARM_HELPER") != "1" {
		return
	}
	root := os.Getenv("PRGATE_WARM_ROOT")
	logFile := os.Getenv("PRGATE_WARM_LOG")
	headSHA := os.Getenv("PRGATE_WARM_HEAD")
	if headSHA == "" {
		headSHA = "head"
	}

	var args []string
	for i, a := range os.Args {
		if a == "--" {
			args = os.Args[i+1:]
			break
		}
	}
	record := func(line string) {
		if logFile == "" {
			return
		}
		f, err := os.OpenFile(logFile, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
		if err == nil {
			_, _ = fmt.Fprintln(f, line)
			_ = f.Close()
		}
	}

	isMCP := len(args) > 0 && args[len(args)-1] == "mcp"
	if !isMCP {
		record("cli:" + strings.Join(args, " "))
		os.Exit(2)
	}

	record(fmt.Sprintf("mcp_spawn:%d", os.Getpid()))
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 64<<10), 4<<20)
	writeJSON := func(v any) {
		b, _ := json.Marshal(v)
		b = append(b, '\n')
		_, _ = os.Stdout.Write(b)
	}
	repoAttr := map[string]any{"root": root, "store": filepath.Join(root, ".devmap/devmap.sqlite")}
	for scanner.Scan() {
		var req map[string]any
		if err := json.Unmarshal(scanner.Bytes(), &req); err != nil {
			continue
		}
		method, _ := req["method"].(string)
		id, hasID := req["id"]
		if !hasID {
			continue
		}
		switch method {
		case "initialize":
			writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"result": map[string]any{
					"protocolVersion": "2025-11-25",
					"capabilities":    map[string]any{"tools": map[string]any{}},
					"serverInfo":      map[string]any{"name": "devmap", "version": "0.2.5"},
				},
			})
		case "tools/list":
			writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"result": map[string]any{
					"tools": []map[string]any{
						{
							"name": "devmap_access",
							"inputSchema": map[string]any{
								"type": "object",
								"properties": map[string]any{
									"target":  map[string]any{"type": "string"},
									"targets": map[string]any{"type": "array"},
								},
							},
						},
					},
				},
			})
		case "tools/call":
			params, _ := req["params"].(map[string]any)
			name, _ := params["name"].(string)
			arguments, _ := params["arguments"].(map[string]any)
			record("mcp_call:" + name)

			var sc map[string]any
			switch name {
			case "devmap_blast":
				seeds := make([]map[string]any, 32)
				for i := range seeds {
					seeds[i] = map[string]any{
						"file_path":      fmt.Sprintf("pkg/f%02d.go", i),
						"qualified_name": fmt.Sprintf("pkg/f%02d.go::Fn%02d", i, i),
						"start_line":     1,
						"end_line":       5,
					}
				}
				sc = map[string]any{
					"repository": repoAttr,
					"change":     "base.." + headSHA,
					"complete":   true,
					"changed_files": []map[string]any{
						{"path": "pkg/a.go", "status": map[string]any{"kind": "modified"}},
						{"path": "pkg/b.go", "status": map[string]any{"kind": "modified"}},
						{"path": "pkg/c.go", "status": map[string]any{"kind": "modified"}},
						{"path": "pkg/d.go", "status": map[string]any{"kind": "modified"}},
					},
					"seeds":        seeds,
					"impacted":     []any{},
					"tests":        []any{},
					"unattributed": []any{},
					"unavailable":  []any{},
				}
			case "devmap_diff_check":
				sc = map[string]any{
					"repository":               repoAttr,
					"change":                   "base.." + headSHA,
					"base_sha":                 arguments["since"],
					"head_sha":                 headSHA,
					"complete":                 true,
					"cancelled":                false,
					"files_total":              4,
					"files_checked":            4,
					"files_skipped_non_source": 0,
					"findings":                 []any{},
					"degraded":                 []any{},
				}
			case "devmap_breaking_check":
				sc = map[string]any{
					"repository":  repoAttr,
					"schema":      devmap.BreakingCheckSchemaVersion,
					"base_sha":    "base",
					"head_sha":    headSHA,
					"verdict":     "pass",
					"findings":    []any{},
					"degraded":    []any{},
					"cache_stats": map[string]any{"extractor_mode": "tree_sitter"},
				}
			case "devmap_diagnostics":
				sc = map[string]any{
					"repository":     repoAttr,
					"check":          "snapshot",
					"schema_version": 1,
					"generation_id":  1,
					"dead":           map[string]any{"items": []any{}, "hidden": 0},
					"unwired":        map[string]any{"items": []any{}},
					"clones":         map[string]any{"groups": map[string]any{"items": []any{}}},
					"graph_intel":    map[string]any{"hotspots_computed": true},
				}
			case "devmap_preview":
				file, _ := arguments["file"].(string)
				sc = map[string]any{
					"repository":          repoAttr,
					"file_path":           file,
					"parse_status":        "ok",
					"delta_available":     true,
					"file_is_indexed":     true,
					"compared_against":    "index",
					"symbols":             []any{},
					"bodies_not_compared": 0,
					"ambiguous_callers":   0,
					"broken_callers": map[string]any{
						"items":     []any{},
						"shown":     0,
						"hidden":    0,
						"total":     0,
						"truncated": false,
					},
				}
			case "devmap_shape_check":
				sc = map[string]any{
					"repository":     repoAttr,
					"checks":         []any{},
					"mismatch_count": 0,
					"mismatches":     []any{},
					"scan":           map[string]any{"complete": true, "scanned_files": 4},
				}
			case "devmap_access":
				rawTargets, _ := arguments["targets"].([]any)
				results := make([]map[string]any, 0, len(rawTargets))
				for _, raw := range rawTargets {
					sym, _ := raw.(string)
					results = append(results, map[string]any{
						"target": sym, "writes": []any{}, "reads": []any{}, "truncated": false, "unrecorded_sites": 0,
					})
				}
				sc = map[string]any{
					"repository":  repoAttr,
					"index_state": "ready",
					"targets":     rawTargets,
					"results":     results,
				}
			}
			writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"result": map[string]any{
					"isError":           false,
					"structuredContent": sc,
				},
			})
		}
	}
	os.Exit(0)
}

func makePRGateWarmHelperBin(t *testing.T, root, logFile, headSHA string) string {
	t.Helper()
	testBin, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	wrapper := filepath.Join(dir, "devmap")
	script := fmt.Sprintf("#!/bin/sh\nexport GO_WANT_PRGATE_WARM_HELPER=1\nexport PRGATE_WARM_ROOT=%q\nexport PRGATE_WARM_LOG=%q\nexport PRGATE_WARM_HEAD=%q\nexec %q -test.run=^TestPRGateWarmWorkerHelperProcess$ -- \"$@\"\n",
		root, logFile, headSHA, testBin)
	if err := os.WriteFile(wrapper, []byte(script), 0o700); err != nil { // #nosec G306 -- test executable
		t.Fatal(err)
	}
	return wrapper
}

func initTempGitRepoForPRGate(t *testing.T, files map[string]string, modified map[string]string) (root, baseSHA, headSHA string) {
	t.Helper()
	root = t.TempDir()
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = root
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=Test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=Test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	runGit("init", "-b", "main")
	for rel, content := range files {
		abs := filepath.Join(root, rel)
		if err := os.MkdirAll(filepath.Dir(abs), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(abs, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	runGit("add", ".")
	runGit("commit", "-m", "base")
	baseSHA = runGit("rev-parse", "HEAD")

	for rel, content := range modified {
		abs := filepath.Join(root, rel)
		if err := os.MkdirAll(filepath.Dir(abs), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(abs, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	runGit("add", ".")
	runGit("commit", "-m", "head")
	headSHA = runGit("rev-parse", "HEAD")
	return root, baseSHA, headSHA
}

func TestRunPRGatePreviewsSharesParentWarmSessionAcross4Workers(t *testing.T) {
	baseFiles := map[string]string{}
	modFiles := map[string]string{}
	changed := make([]string, 0, 8)
	for i := 0; i < 8; i++ {
		rel := fmt.Sprintf("pkg/f%02d.go", i)
		baseFiles[rel] = fmt.Sprintf("package pkg\nfunc Fn%02d() int { return %d }\n", i, i)
		modFiles[rel] = fmt.Sprintf("package pkg\nfunc Fn%02d() int { return %d }\n", i, i+100)
		changed = append(changed, rel)
	}
	root, baseSHA, headSHA := initTempGitRepoForPRGate(t, baseFiles, modFiles)
	logFile := filepath.Join(t.TempDir(), "preview.log")
	bin := makePRGateWarmHelperBin(t, root, logFile, headSHA)

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	dm := devmap.New(bin, root)
	dm.Timeout = 10 * time.Second
	dm.EnableWarmMCPContext(ctx)
	defer dm.Close()

	git, err := proc.NewGitSession(root)
	if err != nil {
		t.Fatalf("NewGitSession failed: %v", err)
	}
	results := runPRGatePreviews(ctx, git, dm, baseSHA, changed, nil)
	if len(results) != 8 {
		t.Fatalf("got %d preview results, want 8", len(results))
	}
	for i, res := range results {
		wantPath := fmt.Sprintf("pkg/f%02d.go", i)
		if res.Path != wantPath || res.Err != nil || res.Report == nil {
			t.Fatalf("results[%d] = %+v, want clean report for %s", i, res, wantPath)
		}
	}

	rawLog, err := os.ReadFile(logFile)
	if err != nil {
		t.Fatal(err)
	}
	logStr := string(rawLog)
	if strings.Contains(logStr, "cli:") {
		t.Fatalf("expected 0 cold CLI invocations, log:\n%s", logStr)
	}
	if strings.Count(logStr, "mcp_spawn:") != 1 {
		t.Fatalf("expected 1 shared warm MCP process across all 4 workers, log:\n%s", logStr)
	}
	if strings.Count(logStr, "mcp_call:devmap_preview") != 8 {
		t.Fatalf("expected 8 devmap_preview calls, log:\n%s", logStr)
	}
}

func TestPRGateWarmMCPSharesOneSessionWith32Seeds(t *testing.T) {
	baseFiles := map[string]string{
		"pkg/a.go": "package pkg\nfunc A() int { return 1 }\n",
		"pkg/b.go": "package pkg\nfunc B() int { return 2 }\n",
		"pkg/c.go": "package pkg\nfunc C() int { return 3 }\n",
		"pkg/d.go": "package pkg\nfunc D() int { return 4 }\n",
	}
	modFiles := map[string]string{
		"pkg/a.go": "package pkg\nfunc A() int { return 11 }\n",
		"pkg/b.go": "package pkg\nfunc B() int { return 22 }\n",
		"pkg/c.go": "package pkg\nfunc C() int { return 33 }\n",
		"pkg/d.go": "package pkg\nfunc D() int { return 44 }\n",
	}
	root, baseSHA, headSHA := initTempGitRepoForPRGate(t, baseFiles, modFiles)
	logFile := filepath.Join(t.TempDir(), "gate.log")
	bin := makePRGateWarmHelperBin(t, root, logFile, headSHA)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
	dcredactBin := makeFakeDCRedactForPRGate(t)

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	rep, exitCode := evaluateAndEmitPRGate(ctx, prGateEvalOptions{
		Root:             root,
		BaseSHA:          baseSHA,
		HeadSHA:          headSHA,
		Mode:             "advisory",
		Format:           "json",
		JSONOut:          filepath.Join(t.TempDir(), "report.json"),
		DevmapFlag:       bin,
		DCVerifyFlag:     dcverifyBin,
		DCRedactFlag:     dcredactBin,
		BuildIndex:       false,
		AccessProvenance: true,
		Timeout:          15 * time.Second,
	})
	if exitCode != prgate.ExitPass {
		t.Fatalf("exitCode = %d, want %d (rep=%+v)", exitCode, prgate.ExitPass, rep)
	}
	if rep.Summary.ReadOnlySeeds != 32 {
		t.Fatalf("ReadOnlySeeds = %d, want 32", rep.Summary.ReadOnlySeeds)
	}

	rawLog, err := os.ReadFile(logFile)
	if err != nil {
		t.Fatal(err)
	}
	logStr := string(rawLog)
	for _, line := range strings.Split(strings.TrimSpace(logStr), "\n") {
		if strings.HasPrefix(line, "cli:") && !strings.Contains(line, "prgate-bundle") {
			t.Fatalf("expected 0 cold CLI stage invocations after prgate-bundle fallback, log:\n%s", logStr)
		}
	}
	if strings.Count(logStr, "mcp_spawn:") != 1 {
		t.Fatalf("expected exactly 1 warm MCP spawn for entire PR gate, log:\n%s", logStr)
	}
	for _, want := range []string{
		"mcp_call:devmap_blast",
		"mcp_call:devmap_diff_check",
		"mcp_call:devmap_breaking_check",
		"mcp_call:devmap_diagnostics",
		"mcp_call:devmap_preview",
		"mcp_call:devmap_shape_check",
		"mcp_call:devmap_access",
	} {
		if !strings.Contains(logStr, want) {
			t.Errorf("missing expected warm MCP call %q in log:\n%s", want, logStr)
		}
	}
	if strings.Count(logStr, "mcp_call:devmap_access") != 1 {
		t.Fatalf("expected 1 batched devmap_access call for 32 seeds, log:\n%s", logStr)
	}
}

func TestPRGateWarmMCPMatchesColdCLIByteForByte(t *testing.T) {
	// Locate freshly built devmap binary in workspace (cmd/devcouncil is 4 dirs below repo root).
	devmapBin := ""
	for _, cand := range []string{
		filepath.Join("..", "..", "..", "..", "rust", "target", "debug", "devmap"),
		filepath.Join("..", "..", "..", "..", "rust", "target", "release", "devmap"),
		filepath.Join("..", "..", "..", "rust", "target", "debug", "devmap"),
		filepath.Join("..", "..", "..", "rust", "target", "release", "devmap"),
	} {
		if _, err := os.Stat(cand); err == nil {
			devmapBin = cand
			break
		}
	}
	if devmapBin == "" {
		t.Skip("no built devmap binary found in rust/target/{debug,release}/devmap")
	}
	absBin, err := filepath.Abs(devmapBin)
	if err != nil {
		t.Fatal(err)
	}

	baseFiles := map[string]string{
		"go.mod":     "module example.com/demo\n\ngo 1.22\n",
		"pkg/lib.go": "package pkg\n\nvar State int\n\nfunc Compute(x int) int {\n\treturn x + 1\n}\n\nfunc Mutate(x int) {\n\tState = x\n}\n",
		"pkg/use.go": "package pkg\n\nfunc Caller() int {\n\tMutate(1)\n\treturn Compute(2)\n}\n",
	}
	modFiles := map[string]string{
		"pkg/lib.go": "package pkg\n\nvar State int\n\nfunc Compute(x int) int {\n\treturn x + 2\n}\n\nfunc Mutate(x int) {\n\tState = x + 1\n}\n",
	}
	root, baseSHA, headSHA := initTempGitRepoForPRGate(t, baseFiles, modFiles)

	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	// Build index once on the repo, then clone the directory so cold CLI and
	// warm MCP runs start from an identical index and cold breaking-check cache.
	builder := devmap.New(absBin, root)
	if _, err := builder.Build(ctx, 30*time.Second); err != nil {
		t.Fatalf("devmap build failed: %v", err)
	}
	warmRoot := filepath.Join(t.TempDir(), "warm-repo")
	if out, err := exec.Command("cp", "-a", root, warmRoot).CombinedOutput(); err != nil {
		t.Fatalf("cp -a failed: %v: %s", err, out)
	}

	changedPaths := []string{"pkg/lib.go"}

	runPipeline := func(repoRoot string, warm bool) prgate.Report {
		t.Helper()
		git, err := proc.NewGitSession(repoRoot)
		if err != nil {
			t.Fatalf("NewGitSession failed: %v", err)
		}
		dm := devmap.New(absBin, repoRoot)
		dm.Timeout = 30 * time.Second
		if warm {
			dm.EnableWarmMCPContext(ctx)
			defer dm.Close()
		}

		blast, blastErr := dm.Blast(ctx, baseSHA)
		diffCheck, diffCheckErr := dm.DiffCheck(ctx, baseSHA)
		breaking, breakingErr := dm.BreakingCheck(ctx, baseSHA, headSHA)
		diag, diagErr := dm.Diagnostics(ctx, devmap.DiagnosticsOptions{Paths: changedPaths})
		var previews []prgate.PreviewCheckResult
		if warm {
			previews = runPRGatePreviews(ctx, git, dm, baseSHA, changedPaths, blast)
		} else {
			// Cold baseline: each file evaluated by a fresh cold client without warm MCP.
			for _, relPath := range changedPaths {
				baseRes, baseErr := git.Run(ctx, pipeline.PreviewMaxFileBytes, "show", baseSHA+":"+relPath)
				if baseErr != nil || baseRes.ExitCode != 0 {
					t.Fatalf("git show failed: %v", baseErr)
				}
				cold := devmap.New(absBin, repoRoot)
				cold.Timeout = 30 * time.Second
				rep, err := cold.Preview(ctx, relPath, baseRes.Stdout)
				if err == nil {
					normalizePRGatePreviewDirection(rep)
				}
				previews = append(previews, prgate.PreviewCheckResult{Path: relPath, Report: rep, Err: err})
			}
		}
		shapeCheck, shapeCheckErr := dm.ShapeCheck(ctx, "")
		var accessSummary *prgate.AccessProvenanceSummary
		if blastErr == nil && blast != nil {
			accessSummary = prgate.CollectAccessProvenance(ctx, dm, blast.Seeds, prgate.AccessProvenanceOptions{
				Timeout: prgate.DefaultAccessTimeout,
			})
		}

		return prgate.Evaluate(prgate.EvalInput{
			Mode:             "enforce",
			BaseSHA:          baseSHA,
			HeadSHA:          headSHA,
			MergeBaseSHA:     baseSHA,
			Range:            verify.RangeResult{ChangedFiles: changedPaths},
			Blast:            blast,
			BlastErr:         blastErr,
			DiffCheck:        diffCheck,
			DiffCheckErr:     diffCheckErr,
			Previews:         previews,
			ShapeCheck:       shapeCheck,
			ShapeCheckErr:    shapeCheckErr,
			Diagnostics:      diag,
			DiagnosticsErr:   diagErr,
			Breaking:         breaking,
			BreakingErr:      breakingErr,
			AccessProvenance: accessSummary,
		})
	}

	coldRep := runPipeline(root, false)
	warmRep := runPipeline(warmRoot, true)

	if coldRep.ExitCode != warmRep.ExitCode {
		t.Fatalf("exit code mismatch: cold=%d warm=%d", coldRep.ExitCode, warmRep.ExitCode)
	}
	coldJSON, err := prgate.RenderJSON(coldRep)
	if err != nil {
		t.Fatal(err)
	}
	warmJSON, err := prgate.RenderJSON(warmRep)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(coldJSON, warmJSON) {
		t.Fatalf("JSON output mismatch between cold CLI and warm MCP:\n--- COLD ---\n%s\n--- WARM ---\n%s", coldJSON, warmJSON)
	}
	coldMD := prgate.RenderMarkdown(coldRep)
	warmMD := prgate.RenderMarkdown(warmRep)
	if coldMD != warmMD {
		t.Fatalf("Markdown output mismatch between cold CLI and warm MCP:\n--- COLD ---\n%s\n--- WARM ---\n%s", coldMD, warmMD)
	}
	coldSARIF, err := prgate.RenderSARIF(coldRep)
	if err != nil {
		t.Fatal(err)
	}
	warmSARIF, err := prgate.RenderSARIF(warmRep)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(coldSARIF, warmSARIF) {
		t.Fatalf("SARIF output mismatch between cold CLI and warm MCP:\n--- COLD ---\n%s\n--- WARM ---\n%s", coldSARIF, warmSARIF)
	}
}
