package devmap

import (
	"bytes"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// contractPath is protocols/devmap/stdio.v1.json, the document that says what
// devmap's stdout promises this package.
var contractPath = filepath.Join("..", "..", "..", "..", "protocols", "devmap", "stdio.v1.json")

type contractDoc struct {
	Required map[string]string            `json:"required"`
	Nested   map[string]map[string]string `json:"nested"`
	Absent   []string                     `json:"absent"`
}

func loadContract(t *testing.T) map[string]contractDoc {
	t.Helper()
	raw, err := os.ReadFile(contractPath)
	if err != nil {
		t.Fatal(err)
	}
	var contract struct {
		Documents map[string]contractDoc `json:"documents"`
	}
	if err := json.Unmarshal(raw, &contract); err != nil {
		t.Fatal(err)
	}
	if len(contract.Documents) == 0 {
		t.Fatal("the contract names no documents")
	}
	return contract.Documents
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
		case jsonType(got) != typ:
			problems = append(problems, field+" is "+jsonType(got)+", want "+typ)
		}
	}
	for field, inner := range want.Nested {
		obj, _ := doc[field].(map[string]any)
		for name, typ := range inner {
			if got, ok := obj[name]; !ok || jsonType(got) != typ {
				problems = append(problems, field+"."+name+" is not "+typ)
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
	// these arrays (protocols/devmap/stdio.v1.json, integrate_report). DevMap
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
		Required: map[string]string{"generation_id": "number", "unchanged": "boolean"},
		Nested:   map[string]map[string]string{"discovery_refusals": {"total": "number"}},
		Absent:   []string{"check_ok"},
	}
	good := map[string]any{
		"generation_id":      float64(1),
		"unchanged":          true,
		"discovery_refusals": map[string]any{"total": float64(0)},
	}
	if problems := conforms(good, want); len(problems) != 0 {
		t.Fatalf("expected valid doc to conform, got %v", problems)
	}

	missing := map[string]any{
		"unchanged":          true,
		"discovery_refusals": map[string]any{"total": float64(0)},
	}
	if problems := conforms(missing, want); len(problems) == 0 {
		t.Fatal("expected missing required field to fail conforms")
	}

	retyped := map[string]any{
		"generation_id":      "1",
		"unchanged":          true,
		"discovery_refusals": map[string]any{"total": float64(0)},
	}
	if problems := conforms(retyped, want); len(problems) == 0 {
		t.Fatal("expected retyped required field to fail conforms")
	}

	forbidden := map[string]any{
		"generation_id":      float64(1),
		"unchanged":          true,
		"discovery_refusals": map[string]any{"total": float64(0)},
		"check_ok":           false,
	}
	if problems := conforms(forbidden, want); len(problems) == 0 {
		t.Fatal("expected forbidden absent field to fail conforms")
	}
}

// TestTheLiveStdioContractReplay replays protocols/devmap/stdio.v1.json against
// the real binary: every document the contract names is produced by a real
// command and checked against it, and the error envelope is shown to be
// distinguishable from a report.
func TestTheLiveStdioContractReplay(t *testing.T) {
	bin := devmapBinary(t)
	contract := loadContract(t)
	home := t.TempDir()
	root := gitFixtureRepo(t)
	t.Cleanup(func() { makeWritableTree(root) })

	servers := []byte(`{"servers":[{"name":"contract-probe","command":"` +
		testsupport.AbsoluteFixturePath("/opt/probe/bin/probe") + `","args":["mcp"]}]}`)

	replayed := map[string]bool{}
	check := func(name string, doc map[string]any) {
		t.Helper()
		want, ok := contract[name]
		if !ok {
			t.Fatalf("the contract has no %q document", name)
		}
		replayed[name] = true
		if problems := conforms(doc, want); len(problems) > 0 {
			t.Errorf("%s departs from protocols/devmap/stdio.v1.json: %v\n%v", name, problems, doc)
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

	// Guard against unexercised contract documents.
	for name := range contract {
		if !replayed[name] {
			t.Errorf("protocols/devmap/stdio.v1.json defines %q, but TestTheLiveStdioContractReplay did not replay it", name)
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

func devmapStdoutRaw(t *testing.T, bin, home string, stdin []byte, args ...string) []byte {
	t.Helper()
	cmd := exec.Command(bin, args...)
	cmd.Env = testsupport.HostConfigChildEnv(home)
	cmd.Stdin = bytes.NewReader(stdin)
	var out bytes.Buffer
	cmd.Stdout = &out
	_ = cmd.Run()
	raw := bytes.TrimSpace(out.Bytes())
	if idx := bytes.IndexByte(raw, '\n'); idx >= 0 {
		raw = raw[:idx]
	}
	if len(raw) == 0 {
		t.Fatalf("devmap %v wrote empty stdout", args)
	}
	return raw
}

// TestDevmapLiveStdioSchemaReplay replays the real devmap binary across all
// invoked subcommands and validates every JSON response against the generated
// Draft 2020-12 schema at protocols/devmap/stdio.v1.schema.json.
func TestDevmapLiveStdioSchemaReplay(t *testing.T) {
	bin := devmapBinary(t)
	schemaPath := filepath.Join("..", "..", "..", "..", "protocols", "devmap", "stdio.v1.schema.json")
	schema := testsupport.LoadJSONSchema(t, schemaPath)

	home := t.TempDir()
	root := fixtureRepo(t)
	if err := os.WriteFile(filepath.Join(root, "app.go"),
		[]byte("package main\n\nimport \"fmt\"\n\nfunc Helper(x int) int { return x + 1 }\nfunc Unused() int { return 42 }\nfunc main() { fmt.Println(Helper(1)) }\n"),
		0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "README.md"),
		[]byte("# Demo\nCalls `Helper`.\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, gitArgs := range [][]string{
		{"init", "-b", "main"},
		{"config", "user.name", "Test"},
		{"config", "user.email", "test@example.com"},
		{"add", "."},
		{"commit", "-m", "init"},
	} {
		gitCmd := exec.Command("git", gitArgs...)
		gitCmd.Dir = root
		if out, err := gitCmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", gitArgs, err, out)
		}
	}

	validate := func(cmdName string, stdin []byte, args ...string) {
		t.Helper()
		raw := devmapStdoutRaw(t, bin, home, stdin, args...)
		schema.AssertValidPointer(t, "devmap "+cmdName, "#/$defs/DevmapCommandsSchema/properties/"+cmdName, raw)
	}

	validate("build", nil, "--json", "build", root)
	validate("build_unchanged", nil, "--json", "build", root)
	validate("status", nil, "--json", "status", "--root", root)
	validate("search", nil, "--json", "search", "--root", root, "Helper")
	validate("dead", nil, "--json", "dead", "--root", root)
	validate("deps", nil, "--json", "deps", "--root", root, "app.go")
	validate("neighbors", nil, "--json", "neighbors", "--root", root, "app.go::Helper")
	validate("manifest", nil, "--json", "manifest", root)
	validate("explore", nil, "--json", "explore", "--root", root, "Helper")
	validate("impact", nil, "--json", "impact", "--root", root, "app.go::Helper")
	validate("trace", nil, "--json", "trace", "--root", root, "main")
	validate("affected", nil, "--json", "affected", "--root", root, "app.go")
	validate("ask", nil, "--json", "ask", "--root", root, "--evidence", "Helper")
	validate("blast", nil, "--json", "blast", "--root", root, "--at", "HEAD")
	validate("suspects", nil, "--json", "suspects", "--root", root, "--since", "HEAD", "Helper")
	validate("skeleton", nil, "--json", "skeleton", "--root", root, "app.go")
	validate("literals", nil, "--json", "literals", "--root", root, "--", "42")
	validate("doc_drift", nil, "--json", "doc-drift", "--root", root)
	validate("routes", nil, "--json", "routes", "--root", root)
	validate("api_impact", nil, "--json", "api-impact", "--root", root, "/health")
	validate("cypher", nil, "--json", "cypher", "--root", root, "MATCH (n:Function) RETURN n.name LIMIT 1")
	validate("preview", []byte("package main\nfunc Helper(x int) int { return x + 2 }\nfunc main() { _ = Helper(1) }\n"),
		"--json", "preview", "--root", root, "--file", "app.go")
	validate("doctor", nil, "--json", "doctor", "--root", root)
	validate("paths", nil, "--json", "paths", "--root", root)
	validate("clones", nil, "--json", "clones", "--root", root)
	validate("version", nil, "--json", "version")

	servers := []byte(`{"servers":[{"name":"contract-probe","command":"` +
		testsupport.AbsoluteFixturePath("/opt/probe/bin/probe") + `","args":["mcp"]}]}`)
	validate("integrate", servers, "--json", "integrate", "claude", "--project-root", root, "--servers-stdin", "--check")
	validate("integrate", servers, "--json", "integrate", "claude", "--project-root", root, "--servers-stdin")
	validate("integrate_remove", servers, "--json", "integrate", "claude", "--project-root", root, "--servers-stdin",
		"--remove", "--check", "--only-path", filepath.Join(root, ".mcp.json"))

	agentsDoc := []byte(`{"agents":[{"name":"probe-agent","content":"---\nname: probe-agent\ndescription: Probe\n---\n# Probe\n"}],"rules":[]}`)
	validate("agents_install", agentsDoc, "--json", "agents", "install", "--project-root", root, "--agents-stdin", "--dry-run")

	validate("error_envelope", nil, "--json", "status", "--root", filepath.Join(t.TempDir(), "does-not-exist"))
}
