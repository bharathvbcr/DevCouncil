package devmap_test

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func liveDevmapBinary(t *testing.T) string {
	t.Helper()
	if p := os.Getenv("MANVI_MAP_BINARY"); p != "" {
		if _, err := os.Stat(p); err == nil {
			return p
		}
		t.Skipf("MANVI_MAP_BINARY=%s is not there; the live contract is unverified in this run", p)
	}
	p, err := exec.LookPath("devmap")
	if err != nil {
		t.Skip("devmap is not on PATH; the live contract with the producer is unverified in this run")
	}
	if runtime.GOOS == "windows" {
		return testsupport.StableCopy(t, p)
	}
	return p
}

func liveFixtureRepo(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	for path, body := range map[string]string{
		"go.mod": "module example.com/m\n\ngo 1.24\n",
		"pkga/a.go": "package pkga\n\n" +
			"func Alpha() int { return Helper() }\n" +
			"func Helper() int { return 1 }\n" +
			"func NeverCalled() int { return 2 }\n",
		"pkgb/b.go": "package pkgb\n\n" +
			"import \"example.com/m/pkga\"\n\n" +
			"func Beta() int { return pkga.Alpha() }\n",
	} {
		full := filepath.Join(dir, path)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return dir
}

// TestTheLiveContractHolds is one round trip through every command this package
// calls, asserting the field names it decodes into actually arrive.
func TestTheLiveContractHolds(t *testing.T) {
	bin := liveDevmapBinary(t)
	root := liveFixtureRepo(t)
	c := devmap.New(bin, root)
	c.Timeout = 60 * time.Second
	ctx := context.Background()

	report, err := c.Build(ctx, 5*time.Minute)
	if err != nil {
		t.Fatalf("build: %v", err)
	}
	if files, ok := report.Stat("files_indexed"); !ok || files < 2 {
		t.Fatalf("files_indexed = %d (present=%v), want at least the 2 sources written", files, ok)
	}
	if !report.Clean() {
		t.Fatalf("a build of two clean files reported: %v", report.Degraded())
	}

	status, err := c.Available(ctx)
	if err != nil {
		t.Fatalf("available after a build: %v", err)
	}
	if status.GenerationID <= 0 || status.NodeCount <= 0 || status.EdgeCount <= 0 {
		t.Fatalf("status decoded to empty counts, so its field names have moved: %+v", status)
	}
	if !status.IsFresh {
		t.Errorf("an index built from the tree as it stands must report fresh: %+v", status)
	}

	found, err := c.Search(ctx, "Alpha")
	if err != nil {
		t.Fatalf("search: %v", err)
	}
	if len(found.Items) == 0 {
		t.Fatal("a symbol that exists was not found; the query contract has moved")
	}
	var sawAlpha bool
	for _, s := range found.Items {
		if s.Name == "Alpha" && strings.HasSuffix(s.FilePath, "pkga/a.go") {
			sawAlpha = true
		}
	}
	if !sawAlpha {
		t.Fatalf("search returned items carrying no name or path this build reads: %+v", found.Items)
	}

	edges, err := c.Deps(ctx, "pkga/a.go")
	if err != nil {
		t.Fatalf("deps: %v", err)
	}
	if len(edges.Items) == 0 {
		t.Fatal("a file with callers and callees reported no edges")
	}
	touching := 0
	for _, e := range edges.Items {
		if strings.Contains(e.SourceFile, "pkga/a.go") || strings.Contains(e.TargetFile, "pkga/a.go") {
			touching++
		}
	}
	if touching == 0 {
		t.Fatalf("no returned edge names the file it was asked about: %+v", edges.Items)
	}

	if _, err := c.Dead(ctx); err != nil {
		t.Fatalf("dead: %v", err)
	}

	mapPath := filepath.Join(root, "repo_map.json")
	graphPath := filepath.Join(root, "code_graph.json")
	manifest, err := c.Manifest(ctx, mapPath, graphPath)
	if err != nil {
		t.Fatalf("manifest: %v", err)
	}
	if manifest.GenerationID <= 0 {
		t.Fatal("manifest reported no generation; the artifact check would be unverified against every index")
	}
	if !manifest.Clean() {
		t.Fatalf("a manifest of a clean two-file index reported: %v", manifest.Degraded())
	}
	if manifest.GenerationID != status.GenerationID {
		t.Fatalf("manifest rendered generation %d and the index holds %d",
			manifest.GenerationID, status.GenerationID)
	}

	m, err := repomap.Load(graphPath)
	if err != nil {
		t.Fatalf("the artifact devmap just wrote does not load: %v", err)
	}
	p := m.Provenance()
	if !p.Stamped {
		t.Fatal("the artifact carries no generation stamp, so the divergence check cannot run on it")
	}
	if p.GenerationID != status.GenerationID {
		t.Fatalf("artifact generation %d, index generation %d", p.GenerationID, status.GenerationID)
	}
	if notes := m.DisagreementsWith(status.GenerationID, status.NodeCount); len(notes) != 0 {
		t.Fatalf("a freshly written artifact must not read as diverged from the index it came from: %v", notes)
	}
	if p.SchemaVersion != repomap.SupportedSchema {
		t.Errorf("the producer now writes schema %d and this build reads %d; "+
			"check what moved before raising SupportedSchema", p.SchemaVersion, repomap.SupportedSchema)
	}

	assertLiveBlast(t, c, root)
}

func assertLiveBlast(t *testing.T, c *devmap.Client, root string) {
	t.Helper()
	ctx := context.Background()
	git := func(args ...string) string {
		t.Helper()
		full := append([]string{"-c", "user.name=t", "-c", "user.email=t@example.com",
			"-c", "commit.gpgsign=false", "-c", "core.hooksPath=" + os.DevNull}, args...)
		cmd := exec.Command("git", full...)
		cmd.Dir = root
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %s: %v\n%s", strings.Join(args, " "), err, out)
		}
		return strings.TrimSpace(string(out))
	}
	write := func(rel, body string) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(root, rel), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	git("init", "-q")
	write("pkga/a_test.go", "package pkga\n\nimport \"testing\"\n\nfunc TestAlpha(t *testing.T) {\n\tif Alpha() != 1 {\n\t\tt.Fatal(\"alpha\")\n\t}\n}\n")
	git("add", "go.mod", "pkga", "pkgb")
	git("commit", "-q", "-m", "base")
	write("pkga/a.go", "package pkga\n\n"+
		"func Alpha() int { return Helper() }\n"+
		"func Helper() int {\n\treturn 1\n}\n"+
		"func NeverCalled() int { return 2 }\n")
	git("commit", "-q", "-a", "-m", "touch helper")
	if _, err := c.Build(ctx, 5*time.Minute); err != nil {
		t.Fatalf("build at the new head: %v", err)
	}

	b, err := c.Blast(ctx, "HEAD~1")
	if err != nil {
		t.Fatalf("blast: %v", err)
	}
	if head := git("rev-parse", "HEAD"); b.Head() != head {
		t.Errorf("the blast's head %q is not the indexed head %q, so a caller cannot tell a stale index from a current one", b.Head(), head)
	}
	if len(b.ChangedFiles) != 1 || b.ChangedFiles[0].Path != "pkga/a.go" || b.ChangedFiles[0].Status != "modified" {
		t.Errorf("changed_files = %+v", b.ChangedFiles)
	}
	var seeded bool
	for _, s := range b.Seeds {
		seeded = seeded || (s.FilePath == "pkga/a.go" && strings.HasSuffix(s.QualifiedName, "Helper"))
	}
	if !seeded {
		t.Errorf("the changed symbol is not among the seeds, so its field names have moved: %+v", b.Seeds)
	}
	var reachedAlpha bool
	for _, im := range b.Impacted {
		reachedAlpha = reachedAlpha || (im.FilePath == "pkga/a.go" && strings.HasSuffix(im.QualifiedName, "Alpha") && im.Distance >= 1)
	}
	if !reachedAlpha {
		t.Errorf("the caller of the changed symbol is not in impacted: %+v", b.Impacted)
	}
	var reachedTest bool
	for _, tt := range b.Tests {
		reachedTest = reachedTest || tt.Path == "pkga/a_test.go"
	}
	if !reachedTest {
		t.Errorf("the test that calls the changed symbol is not in tests: %+v", b.Tests)
	}
}
