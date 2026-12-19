package devmap

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// contractPath is protocols/devmap/stdio.v4.json, the current host contract v4
// document that says what devmap's stdout promises this package.
var contractPath = filepath.Join("..", "..", "..", "..", "protocols", "devmap", "stdio.v4.json")

// legacyContractV3Path is protocols/devmap/stdio.v3.json, kept intact for
// legacy replay while consumers migrate to host_contract_version 4.
var legacyContractV3Path = filepath.Join("..", "..", "..", "..", "protocols", "devmap", "stdio.v3.json")

// typeSpec represents either a single JSON type name (e.g. "string") or a
// union array of JSON type names (e.g. ["string", "null"]).
type typeSpec []string

func (ts *typeSpec) UnmarshalJSON(data []byte) error {
	var single string
	if err := json.Unmarshal(data, &single); err == nil {
		if single == "" {
			return fmt.Errorf("empty type name in contract")
		}
		*ts = typeSpec{single}
		return nil
	}
	var union []string
	if err := json.Unmarshal(data, &union); err == nil {
		if len(union) == 0 {
			return fmt.Errorf("empty type union in contract")
		}
		for _, t := range union {
			if t == "" {
				return fmt.Errorf("empty type name in contract union")
			}
		}
		*ts = typeSpec(union)
		return nil
	}
	return fmt.Errorf("contract type spec must be string or []string, got %s", string(data))
}

func (ts typeSpec) matches(actual string) bool {
	return slices.Contains(ts, actual)
}

func (ts typeSpec) String() string {
	return strings.Join(ts, "|")
}

type contractDoc struct {
	Required map[string]typeSpec            `json:"required"`
	Nested   map[string]map[string]typeSpec `json:"nested"`
	Absent   []string                       `json:"absent"`
}

func loadContractFrom(t *testing.T, path string) (int, map[string]contractDoc) {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var contract struct {
		HostContractVersion int                    `json:"host_contract_version"`
		Documents           map[string]contractDoc `json:"documents"`
	}
	if err := json.Unmarshal(raw, &contract); err != nil {
		t.Fatal(err)
	}
	if len(contract.Documents) == 0 {
		t.Fatalf("%s names no documents", path)
	}
	return contract.HostContractVersion, contract.Documents
}

func loadContract(t *testing.T) (int, map[string]contractDoc) {
	t.Helper()
	return loadContractFrom(t, contractPath)
}

func jsonType(v any) string {
	switch v.(type) {
	case string:
		return "string"
	case float64:
		return "number"
	case bool:
		return "boolean"
	case []any:
		return "array"
	case map[string]any:
		return "object"
	case nil:
		return "null"
	}
	return "unknown"
}

// conforms reports every way `doc` departs from `want`.
func conforms(doc map[string]any, want contractDoc) []string {
	var problems []string
	for field, typ := range want.Required {
		got, ok := doc[field]
		switch {
		case !ok:
			problems = append(problems, "missing "+field)
		case !typ.matches(jsonType(got)):
			problems = append(problems, field+" is "+jsonType(got)+", want "+typ.String())
		}
	}
	for field, inner := range want.Nested {
		obj, _ := doc[field].(map[string]any)
		for name, typ := range inner {
			if got, ok := obj[name]; !ok || !typ.matches(jsonType(got)) {
				problems = append(problems, field+"."+name+" is not "+typ.String())
			}
		}
	}
	for _, field := range want.Absent {
		if _, ok := doc[field]; ok {
			problems = append(problems, "must not carry "+field)
		}
	}
	return problems
}

// devmapStdout runs the live binary under a scratch HOME and returns the first
// JSON document on stdout. A non-zero exit is not an error here: a failing
// --check and a refusal are both answers the contract describes.
func devmapStdout(t *testing.T, bin, home string, stdin []byte, args ...string) map[string]any {
	t.Helper()
	cmd := exec.Command(bin, args...)
	cmd.Env = testsupport.HostConfigChildEnv(home)
	cmd.Stdin = bytes.NewReader(stdin)
	var out bytes.Buffer
	cmd.Stdout = &out
	_ = cmd.Run()
	var doc map[string]any
	if err := json.NewDecoder(&out).Decode(&doc); err != nil {
		t.Fatalf("devmap %v wrote no JSON document on stdout: %v", args, err)
	}
	return doc
}

// A seat-pinned session exports CLAUDE_CONFIG_DIR, and devmap writes the Claude
// host's global config there. devmapStdout must not hand that variable to the
// child: the planted seat comes out byte for byte as it went in, and every file
// the apply reports lies under the scratch roots.
func TestStdioHarnessNeverReachesSeatConfig(t *testing.T) {
	bin := devmapBinary(t)
	seat := t.TempDir()
	planted := filepath.Join(seat, ".claude.json")
	const body = `{"projects":{},"sentinel":"seat-config-do-not-touch"}` + "\n"
	if err := os.WriteFile(planted, []byte(body), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("CLAUDE_CONFIG_DIR", seat)
	home := t.TempDir()
	root := fixtureRepo(t)
	servers := []byte(`{"servers":[{"name":"contract-probe","command":"` +
		testsupport.AbsoluteFixturePath("/opt/probe/bin/probe") + `","args":["mcp"]}]}`)

	doc := devmapStdout(t, bin, home, servers,
		"--json", "integrate", "claude", "--project-root", root, "--servers-stdin")
	if msg, failed := doc["error"]; failed {
		t.Fatalf("the apply refused, so nothing below was exercised: %v", msg)
	}
	if ok, present := doc["check_ok"].(bool); !present {
		t.Fatalf("the apply wrote no integrate report (check_ok missing, got %v): %v", ok, doc)
	}
	// IntegrateReport names the documents it touched under "path" in each of
	// these arrays (protocols/devmap/stdio.v3.json, integrate_report). DevMap
	// reports them canonical, which on Windows is the verbatim `\\?\C:\...`
	// spelling, so they are read through PlainPath as every reader must.
	var paths []string
	for _, key := range []string{"global_mcp", "project_mcp", "hooks", "servers", "guides"} {
		entries, _ := doc[key].([]any)
		for _, entry := range entries {
			if obj, ok := entry.(map[string]any); ok {
				if path, ok := obj["path"].(string); ok && path != "" {
					paths = append(paths, PlainPath(path))
				}
			}
		}
	}
	if len(paths) == 0 {
		t.Fatalf("the integrate report names no path, so the containment check would pass vacuously: %v", doc)
	}
	testsupport.AssertWithin(t, []string{root, home}, paths...)
	underHome := false
	for _, path := range paths {
		if rel, err := filepath.Rel(resolvedPath(home), resolvedPath(path)); err == nil && !strings.HasPrefix(rel, "..") {
			underHome = true
		}
	}
	if !underHome {
		t.Fatalf("no reported path lies under the scratch HOME %s, so the user-level config was not exercised: %v", home, paths)
	}
	after, err := os.ReadFile(planted)
	if err != nil || string(after) != body {
		t.Fatalf("the seat-pinned %s changed (err %v):\n%s", planted, err, after)
	}
	entries, err := os.ReadDir(seat)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 1 {
		t.Fatalf("the seat-pinned directory gained files: %v", entries)
	}
}

// resolvedPath follows symlinks in the longest existing prefix (macOS /var is
// /private/var) so two spellings of one directory compare equal.
func resolvedPath(p string) string {
	p = filepath.Clean(p)
	for q, rest := p, ""; ; q = filepath.Dir(q) {
		if r, err := filepath.EvalSymlinks(q); err == nil {
			return filepath.Join(r, rest)
		}
		if filepath.Dir(q) == q {
			return p
		}
		rest = filepath.Join(filepath.Base(q), rest)
	}
}

// gitFixtureRepo creates a scratch git repository with two commits so git-based
// commands (`blast --since HEAD~1`, `suspects --since HEAD~1`) and stacked
// worktrees (`seed --sync-delta`) can be replayed in isolation.
func gitFixtureRepo(t *testing.T) string {
	t.Helper()
	root := fixtureRepo(t)
	runGit := func(dir string, args ...string) {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = dir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=Contract Test",
			"GIT_AUTHOR_EMAIL=contract@example.com",
			"GIT_COMMITTER_NAME=Contract Test",
			"GIT_COMMITTER_EMAIL=contract@example.com",
		)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v in %s failed: %v\n%s", args, dir, err, out)
		}
	}
	runGit(root, "init")
	runGit(root, "add", ".")
	runGit(root, "commit", "-m", "initial")

	// Second commit modifies pkga/a.go and adds a test file so blast/suspects/affected see history.
	if err := os.WriteFile(filepath.Join(root, "pkga", "a.go"), []byte("package pkga\n\n"+
		"func Alpha() int { return Helper() + 1 }\n"+
		"func Helper() int { return 1 }\n"+
		"func NeverCalled() int { return 2 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "pkga", "a_test.go"), []byte("package pkga\n\n"+
		"import \"testing\"\n\n"+
		"func TestAlpha(t *testing.T) {\n\tif Alpha() == 0 {\n\t\tt.Fatal(\"zero\")\n\t}\n}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(root, "add", ".")
	runGit(root, "commit", "-m", "update Alpha and add test")
	return root
}

// makeWritableTree restores user write permissions under dir before TempDir
// cleanup; `devmap seed --stacked` creates read-only base snapshots under
// `.git/devmap/bases`.
func makeWritableTree(dir string) {
	_ = filepath.WalkDir(dir, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			_ = os.Chmod(path, 0o700)
		} else {
			_ = os.Chmod(path, 0o600)
		}
		return nil
	})
}

// TestStdioContractConformsDetectsDrift verifies that removing or retyping a
// required field or including an absent field is caught by conforms().
func TestStdioContractConformsDetectsDrift(t *testing.T) {
	want := contractDoc{
		Required: map[string]typeSpec{
			"generation_id":   {"number"},
			"unchanged":       {"boolean"},
			"walk_incomplete": {"string", "null"},
		},
		Nested: map[string]map[string]typeSpec{
			"discovery_refusals": {"total": {"number"}},
		},
		Absent: []string{"check_ok"},
	}
	good := map[string]any{
		"generation_id":      float64(1),
		"unchanged":          true,
		"walk_incomplete":    nil,
		"discovery_refusals": map[string]any{"total": float64(0)},
	}
	if problems := conforms(good, want); len(problems) != 0 {
		t.Fatalf("expected valid doc with null walk_incomplete to conform, got %v", problems)
	}
	goodWithReason := map[string]any{
		"generation_id":      float64(1),
		"unchanged":          true,
		"walk_incomplete":    "depth cap reached",
		"discovery_refusals": map[string]any{"total": float64(0)},
	}
	if problems := conforms(goodWithReason, want); len(problems) != 0 {
		t.Fatalf("expected valid doc with string walk_incomplete to conform, got %v", problems)
	}
	badUnionType := map[string]any{
		"generation_id":      float64(1),
		"unchanged":          true,
		"walk_incomplete":    false,
		"discovery_refusals": map[string]any{"total": float64(0)},
	}
	if problems := conforms(badUnionType, want); len(problems) == 0 {
		t.Fatal("expected boolean walk_incomplete to fail [string, null] union conforms")
	}

	missing := map[string]any{
		"unchanged":          true,
		"walk_incomplete":    nil,
		"discovery_refusals": map[string]any{"total": float64(0)},
	}
	if problems := conforms(missing, want); len(problems) == 0 {
		t.Fatal("expected missing required field to fail conforms")
	}

	retyped := map[string]any{
		"generation_id":      "1",
		"unchanged":          true,
		"walk_incomplete":    nil,
		"discovery_refusals": map[string]any{"total": float64(0)},
	}
	if problems := conforms(retyped, want); len(problems) == 0 {
		t.Fatal("expected retyped required field to fail conforms")
	}

	forbidden := map[string]any{
		"generation_id":      float64(1),
		"unchanged":          true,
		"walk_incomplete":    nil,
		"discovery_refusals": map[string]any{"total": float64(0)},
		"check_ok":           false,
	}
	if problems := conforms(forbidden, want); len(problems) == 0 {
		t.Fatal("expected forbidden absent field to fail conforms")
	}

	statusWant := contractDoc{
		Required: map[string]typeSpec{
			"host_contract_version": {"number"},
			"source_freshness":      {"object"},
		},
		Nested: map[string]map[string]typeSpec{
			"source_freshness": {
				"fresh":           {"boolean"},
				"generation_id":   {"number"},
				"verified_age_ms": {"number"},
			},
		},
	}
	statusGood := map[string]any{
		"host_contract_version": float64(3),
		"source_freshness": map[string]any{
			"fresh":           true,
			"generation_id":   float64(1),
			"verified_age_ms": float64(0),
		},
	}
	if problems := conforms(statusGood, statusWant); len(problems) != 0 {
		t.Fatalf("expected valid status doc to conform, got %v", problems)
	}
	statusBoolFreshness := map[string]any{
		"host_contract_version": float64(3),
		"source_freshness":      true,
	}
	if problems := conforms(statusBoolFreshness, statusWant); len(problems) == 0 {
		t.Fatal("expected v1 boolean source_freshness to fail conforms")
	}
	statusMissingNested := map[string]any{
		"host_contract_version": float64(3),
		"source_freshness": map[string]any{
			"fresh": true,
		},
	}
	if problems := conforms(statusMissingNested, statusWant); len(problems) == 0 {
		t.Fatal("expected missing nested source_freshness fields to fail conforms")
	}
	statusRetypedNested := map[string]any{
		"host_contract_version": float64(3),
		"source_freshness": map[string]any{
			"fresh":           "yes",
			"generation_id":   float64(1),
			"verified_age_ms": float64(0),
		},
	}
	if problems := conforms(statusRetypedNested, statusWant); len(problems) == 0 {
		t.Fatal("expected retyped nested source_freshness.fresh to fail conforms")
	}

	// Union types (e.g. ["string", "null"]) unmarshal cleanly and reject booleans or missing keys.
	var unionWant contractDoc
	if err := json.Unmarshal([]byte(`{"required":{"walk_incomplete":["string","null"],"target":"string"}}`), &unionWant); err != nil {
		t.Fatalf("unmarshal union contractDoc: %v", err)
	}
	if problems := conforms(map[string]any{"target": "Alpha", "walk_incomplete": nil}, unionWant); len(problems) != 0 {
		t.Fatalf("expected null walk_incomplete to conform, got %v", problems)
	}
	if problems := conforms(map[string]any{"target": "Alpha", "walk_incomplete": "stopped at depth 2"}, unionWant); len(problems) != 0 {
		t.Fatalf("expected string walk_incomplete to conform, got %v", problems)
	}
	if problems := conforms(map[string]any{"target": "Alpha", "walk_incomplete": false}, unionWant); len(problems) == 0 {
		t.Fatal("expected boolean walk_incomplete to fail conforms")
	}
	if problems := conforms(map[string]any{"target": "Alpha"}, unionWant); len(problems) == 0 {
		t.Fatal("expected missing walk_incomplete to fail conforms")
	}
}

// TestTheLiveStdioContractReplay replays protocols/devmap/stdio.v4.json AND
// legacy protocols/devmap/stdio.v3.json against the real binary: every document
// both contracts name is produced by a real command and checked against them,
// and the error envelope is shown to be distinguishable from a report.
func TestTheLiveStdioContractReplay(t *testing.T) {
	bin := devmapBinary(t)
	wantHostContractVersion, contract := loadContract(t)
	if wantHostContractVersion != HostContractVersion {
		t.Fatalf("protocols/devmap/stdio.v4.json declares host_contract_version=%d, want HostContractVersion=%d",
			wantHostContractVersion, HostContractVersion)
	}
	v3Version, legacyV3 := loadContractFrom(t, legacyContractV3Path)
	if v3Version != 3 {
		t.Fatalf("protocols/devmap/stdio.v3.json declares host_contract_version=%d, want 3", v3Version)
	}
	home := t.TempDir()
	root := gitFixtureRepo(t)
	t.Cleanup(func() { makeWritableTree(root) })

	servers := []byte(`{"servers":[{"name":"contract-probe","command":"` +
		testsupport.AbsoluteFixturePath("/opt/probe/bin/probe") + `","args":["mcp"]}]}`)

	replayed := map[string]bool{}
	replayedV3 := map[string]bool{}
	check := func(name string, doc map[string]any) {
		t.Helper()
		want, ok := contract[name]
		if !ok {
			t.Fatalf("protocols/devmap/stdio.v4.json has no %q document", name)
		}
		replayed[name] = true
		if problems := conforms(doc, want); len(problems) > 0 {
			t.Errorf("%s departs from protocols/devmap/stdio.v4.json: %v\n%v", name, problems, doc)
		}
		if wantV3, ok := legacyV3[name]; ok {
			replayedV3[name] = true
			if problems := conforms(doc, wantV3); len(problems) > 0 {
				t.Errorf("%s departs from legacy protocols/devmap/stdio.v3.json: %v\n%v", name, problems, doc)
			}
		}
	}

	// 1. Build (changed path -> build_result, unchanged path -> build_unchanged_result, build --manifest -> build_manifest_result)
	check("build_result", devmapStdout(t, bin, home, nil, "--json", "build", root))
	check("build_unchanged_result", devmapStdout(t, bin, home, nil, "--json", "build", root))
	check("build_manifest_result", devmapStdout(t, bin, home, nil, "--json", "build", "--manifest", root))

	// 2. Stacked worktree seed --sync-delta (must run while donor root has a clean git tree)
	wtDir := filepath.Join(t.TempDir(), "wt")
	t.Cleanup(func() { makeWritableTree(wtDir) })
	wtCmd := exec.Command("git", "worktree", "add", "-b", "contract-wt", wtDir)
	wtCmd.Dir = root
	if out, err := wtCmd.CombinedOutput(); err != nil {
		t.Fatalf("git worktree add failed: %v\n%s", err, out)
	}
	seedOut := devmapStdout(t, bin, home, nil, "--root", wtDir, "--json", "seed", "--stacked", "--from", root)
	if errMsg, hasErr := seedOut["error"]; hasErr {
		t.Fatalf("seed --stacked --from failed: %v", errMsg)
	}
	check("seed_sync_delta_result", devmapStdout(t, bin, home, nil, "--root", wtDir, "--json", "seed", "--sync-delta"))

	// 3-4. Host integration (integrate + integrate --remove)
	check("integrate_report", devmapStdout(t, bin, home, servers,
		"--json", "integrate", "claude", "--project-root", root, "--servers-stdin", "--check"))
	applied := devmapStdout(t, bin, home, servers,
		"--json", "integrate", "claude", "--project-root", root, "--servers-stdin")
	check("integrate_report", applied)
	check("remove_report", devmapStdout(t, bin, home, servers,
		"--json", "integrate", "claude", "--project-root", root, "--servers-stdin",
		"--remove", "--check", "--only-path", filepath.Join(root, ".mcp.json")))

	// 5-6. Skills & agents installation
	skillsDoc := []byte(`{"skills":[{"name":"contract-skill","content":"# Contract Skill\n"}]}`)
	check("skills_report", devmapStdout(t, bin, home, skillsDoc,
		"--json", "skills", "install", "--project-root", root, "--library-stdin", "--check"))
	agentsDoc := []byte(`{"agents":[{"name":"contract-agent","content":"---\nname: contract-agent\ndescription: Contract probe\n---\n# Agent\n"}],"rules":[]}`)
	check("agents_report", devmapStdout(t, bin, home, agentsDoc,
		"--json", "agents", "install", "--project-root", root, "--agents-stdin", "--check"))

	// 7. Manifest
	artifactDir := t.TempDir()
	check("manifest_result", devmapStdout(t, bin, home, nil,
		"--root", root, "--json", "manifest", root,
		"--output", filepath.Join(artifactDir, "repo_map.json"),
		"--graph-output", filepath.Join(artifactDir, "code_graph.json")))

	// 8-10. Status, paths, doctor
	statusDoc := devmapStdout(t, bin, home, nil, "--root", root, "--json", "status")
	check("status_result", statusDoc)
	assertStatusKeyContract(t, "indexed status", statusDoc)
	unindexedRoot := t.TempDir()
	unindexedStatus := devmapStdout(t, bin, home, nil, "--root", unindexedRoot, "--json", "status")
	assertStatusKeyContract(t, "unindexed status", unindexedStatus)
	if got, ok := statusDoc["host_contract_version"].(float64); !ok || int(got) != wantHostContractVersion || int(got) != HostContractVersion {
		t.Errorf("status_result.host_contract_version = %v, contract declares %d and HostContractVersion = %d",
			statusDoc["host_contract_version"], wantHostContractVersion, HostContractVersion)
	}
	if dbPath, ok := statusDoc["db_path"].(string); !ok || strings.TrimSpace(dbPath) == "" {
		t.Errorf("status_result.db_path = %v, want nonblank string", statusDoc["db_path"])
	}
	check("paths_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "paths"))
	check("doctor_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "doctor"))

	// 11-14. Core graph queries: search, dead, deps, neighbors
	check("search_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "search", "--", "Alpha"))
	check("dead_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "dead"))
	check("deps_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "deps", "--", "pkgb/b.go"))
	check("neighbors_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "neighbors", "--", "Alpha"))

	// 15-19. Advanced queries: explore, impact, trace, affected, ask --evidence
	check("explore_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "explore", "--", "Alpha"))
	check("impact_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "impact", "--", "Alpha"))
	check("trace_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "trace", "--", "Beta", "Helper"))
	check("affected_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "affected", "--", "Alpha"))
	check("ask_evidence_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "ask", "--evidence", "--", "Alpha"))

	// 20-27. Extended queries: blast, suspects, skeleton, literals, doc-drift, routes, api-impact, cypher, preview
	check("blast_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "blast", "--since", "HEAD~1"))
	check("suspects_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "suspects", "--since", "HEAD~1", "Alpha"))
	skeletonDoc := devmapStdout(t, bin, home, nil, "--root", root, "--json", "skeleton", "pkga/a.go")
	check("skeleton_result", skeletonDoc)
	assertItemsCarryFilePath(t, "skeleton_result.items", skeletonDoc["items"], "pkga/a.go")
	check("repo_map_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "repo-map", "--budget", "500"))
	check("lean_tcb_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "lean-tcb"))
	check("literals_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "literals", "--", "zero"))
	check("doc_drift_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "doc-drift"))
	check("routes_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "routes"))
	check("api_impact_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "api-impact", "/api/users"))
	check("cypher_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "cypher", "MATCH (a)-[r:calls]->(b) RETURN a, b LIMIT 5"))
	previewCandidate := []byte("package pkga\n\nfunc Alpha() int { return 42 }\n")
	previewDoc := devmapStdout(t, bin, home, previewCandidate, "--root", root, "--json", "preview", "--file", "pkga/a.go", "--content", "-")
	check("preview_result", previewDoc)
	assertItemsCarryFilePath(t, "preview_result.symbols", previewDoc["symbols"], "pkga/a.go")
	check("access_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "access", "--depth", "2", "--budget", "2000", "--limit", "50", "Alpha"))
	check("writers_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "writers", "--depth", "2", "--budget", "2000", "--limit", "50", "Alpha"))
	check("merge_queue_plan_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "merge-queue-plan", "--allow-degraded", "HEAD"))
	check("semantic_conflicts_result", devmapStdout(t, bin, home, nil, "--root", root, "--json", "semantic-conflicts", "--allow-degraded", "HEAD~1", "HEAD"))

	// Error envelope: a refusal writes the envelope, and the envelope is not a report.
	jsonc := filepath.Join(home, ".cursor", "mcp.json")
	if err := os.MkdirAll(filepath.Dir(jsonc), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(jsonc, []byte("// comment\n{\"mcpServers\":{}}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	refusal := devmapStdout(t, bin, home, nil, "--json", "integrate", "cursor", "--project-root", root, "--check")
	check("error_envelope", refusal)

	// Guard against unexercised contract documents in both v4 and legacy v3.
	for name := range contract {
		if !replayed[name] {
			t.Errorf("protocols/devmap/stdio.v4.json defines %q, but TestTheLiveStdioContractReplay did not replay it", name)
		}
	}
	for name := range legacyV3 {
		if !replayedV3[name] {
			t.Errorf("protocols/devmap/stdio.v3.json defines %q, but TestTheLiveStdioContractReplay did not replay it", name)
		}
	}
}

func assertStatusKeyContract(t *testing.T, label string, doc map[string]any) {
	t.Helper()
	toStrings := func(field string) []string {
		raw, ok := doc[field].([]any)
		if !ok || len(raw) == 0 {
			t.Fatalf("%s missing non-empty %s array: %v", label, field, doc[field])
		}
		out := make([]string, 0, len(raw))
		for _, v := range raw {
			s, ok := v.(string)
			if !ok || s == "" {
				t.Fatalf("%s has non-string or empty entry in %s: %v", label, field, raw)
			}
			out = append(out, s)
		}
		return out
	}
	contains := func(list []string, want string) bool {
		for _, item := range list {
			if item == want {
				return true
			}
		}
		return false
	}
	contentKeys := toStrings("content_bearing_keys")
	if !contains(contentKeys, "was") {
		t.Errorf("%s content_bearing_keys %v missing \"was\"", label, contentKeys)
	}
	pathKeys := toStrings("path_keys")
	for _, want := range []string{"file_path", "path", "source_file", "file"} {
		if !contains(pathKeys, want) {
			t.Errorf("%s path_keys %v missing %q", label, pathKeys, want)
		}
	}
}

func assertItemsCarryFilePath(t *testing.T, label string, raw any, wantPath string) {
	t.Helper()
	items, ok := raw.([]any)
	if !ok || len(items) == 0 {
		t.Fatalf("%s must be a non-empty array, got %T (%v)", label, raw, raw)
	}
	for i, elem := range items {
		m, ok := elem.(map[string]any)
		if !ok {
			t.Fatalf("%s[%d] is not an object: %T", label, i, elem)
		}
		if got, _ := m["file_path"].(string); got != wantPath {
			t.Errorf("%s[%d].file_path = %q, want %q", label, i, got, wantPath)
		}
	}
}
