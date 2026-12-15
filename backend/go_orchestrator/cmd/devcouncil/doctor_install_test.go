package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/agents"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/components"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
)

func TestInspectComponentReceiptsReportsInstalledMissingAndCorrupt(t *testing.T) {
	prefix := t.TempDir()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	goodBin := filepath.Join(bindir, "devmap")
	if err := os.WriteFile(goodBin, []byte("ok"), 0o755); err != nil {
		t.Fatal(err)
	}
	missingBin := filepath.Join(bindir, "dcstore")

	st, err := components.LoadState(prefix)
	if err != nil {
		t.Fatal(err)
	}
	st.Record("devmap", goodBin, components.Origin{Source: "/src"})
	st.Record("dcstore", missingBin, components.Origin{Source: "/src"})
	if err := components.SaveState(st); err != nil {
		t.Fatal(err)
	}

	got := inspectComponentReceipts(prefix)
	if got.ReceiptError != "" {
		t.Fatalf("unexpected receipt error: %s", got.ReceiptError)
	}
	if len(got.Installed) != 2 {
		t.Fatalf("installed = %d, want 2", len(got.Installed))
	}
	if len(got.MissingBinaries) != 1 || !strings.Contains(got.MissingBinaries[0], "dcstore") {
		t.Fatalf("missing_binaries = %v, want dcstore", got.MissingBinaries)
	}

	// Corrupt components.json must surface receipt_error.
	corruptPrefix := t.TempDir()
	corruptReceipt := filepath.Join(corruptPrefix, "share", "devcouncil", "components.json")
	if err := os.MkdirAll(filepath.Dir(corruptReceipt), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(corruptReceipt, []byte("{not json"), 0o644); err != nil {
		t.Fatal(err)
	}
	gotCorrupt := inspectComponentReceipts(corruptPrefix)
	if gotCorrupt.ReceiptError == "" {
		t.Fatal("expected receipt_error for corrupt components.json")
	}
}

func TestInspectPathShadowingDetectsCanonicalAndAliasShadowing(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX executable bits test")
	}
	dirA := t.TempDir()
	dirB := t.TempDir()
	writeExec := func(dir, name, content string) string {
		p := filepath.Join(dir, name)
		if err := os.WriteFile(p, []byte(content), 0o755); err != nil {
			t.Fatal(err)
		}
		return p
	}

	// Canonical binary shadowed across two PATH dirs.
	firstDevmap := writeExec(dirA, "devmap", "v1")
	secondDevmap := writeExec(dirB, "devmap", "v2")

	// Alias shadowed across two PATH dirs.
	firstAlias := writeExec(dirA, "dc-map", "alias1")
	secondAlias := writeExec(dirB, "dc-map", "alias2")

	// Symlink to the same canonical file should NOT be reported as shadowing.
	hostBin := writeExec(dirA, "devcouncil", "host")
	if err := os.Symlink(hostBin, filepath.Join(dirB, "devcouncil")); err != nil {
		t.Fatal(err)
	}

	pathEnv := strings.Join([]string{dirA, dirB}, string(os.PathListSeparator))
	shadows := inspectPathShadowing(pathEnv, nil)

	byName := map[string]pathShadowReport{}
	for _, s := range shadows {
		byName[s.Name] = s
	}
	if s, ok := byName["devmap"]; !ok || s.Resolved != firstDevmap || len(s.Shadowed) != 1 || s.Shadowed[0] != secondDevmap {
		t.Fatalf("devmap shadow = %+v, ok=%v", s, ok)
	}
	if s, ok := byName["dc-map"]; !ok || s.Resolved != firstAlias || len(s.Shadowed) != 1 || s.Shadowed[0] != secondAlias {
		t.Fatalf("dc-map alias shadow = %+v, ok=%v", s, ok)
	}
	if _, ok := byName["devcouncil"]; ok {
		t.Fatalf("symlink to identical real binary falsely reported as shadowing: %+v", byName["devcouncil"])
	}
}

func TestInspectDomainSkillsDriftIsReadOnlyAndDetectsDrift(t *testing.T) {
	root := t.TempDir()

	// Absent receipt -> not_installed, no files created.
	got := inspectDomainSkillsDrift(root)
	if got.Status != "not_installed" {
		t.Fatalf("absent receipt status = %q, want not_installed", got.Status)
	}

	embedded, err := skills.Embedded.Load()
	if err != nil {
		t.Fatal(err)
	}
	if len(embedded) == 0 {
		t.Fatal("expected non-empty embedded domain skills")
	}

	filesMap := map[string]string{}
	for _, sk := range embedded {
		rel := filepath.ToSlash(filepath.Join(".claude/skills", sk.Name, "SKILL.md"))
		full := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, sk.Content, 0o644); err != nil {
			t.Fatal(err)
		}
		filesMap[rel] = "sha256-placeholder"
	}
	receiptBytes, err := json.Marshal(map[string]any{"schema": 1, "files": filesMap})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".devcouncil-skills.json"), receiptBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	// Clean match -> ok.
	got = inspectDomainSkillsDrift(root)
	if got.Status != "ok" || len(got.Missing) != 0 || len(got.Drifted) != 0 {
		t.Fatalf("clean skills status = %+v", got)
	}

	// Modify one skill -> drift, and doctor does not overwrite the modified file.
	targetRel := filepath.ToSlash(filepath.Join(".claude/skills", embedded[0].Name, "SKILL.md"))
	targetFull := filepath.Join(root, filepath.FromSlash(targetRel))
	if err := os.WriteFile(targetFull, []byte("drifted content"), 0o644); err != nil {
		t.Fatal(err)
	}
	got = inspectDomainSkillsDrift(root)
	if got.Status != "drift" || len(got.Drifted) != 1 || got.Drifted[0] != targetRel {
		t.Fatalf("drifted skills = %+v", got)
	}
	after, _ := os.ReadFile(targetFull)
	if string(after) != "drifted content" {
		t.Fatalf("doctor mutated drifted skill file: %q", after)
	}
}

func TestInspectDomainSkillsDriftScopedToReceipt(t *testing.T) {
	embedded, err := skills.Embedded.Load()
	if err != nil {
		t.Fatal(err)
	}
	if len(embedded) < 2 {
		t.Fatalf("expected at least 2 embedded domain skills, got %d", len(embedded))
	}

	writeSkill := func(t *testing.T, root, rel string, content []byte) {
		t.Helper()
		full := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, content, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	writeReceipt := func(t *testing.T, root string, files map[string]string) {
		t.Helper()
		raw, err := json.Marshal(map[string]any{"schema": 1, "files": files})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(root, ".devcouncil-skills.json"), raw, 0o644); err != nil {
			t.Fatal(err)
		}
	}

	t.Run("devmap-only receipt is ok without false drift", func(t *testing.T) {
		root := t.TempDir()
		devmapRel := ".claude/skills/devmap/SKILL.md"
		writeSkill(t, root, devmapRel, []byte("# devmap skill\n"))
		writeReceipt(t, root, map[string]string{
			devmapRel: "sha256-devmap",
		})

		got := inspectDomainSkillsDrift(root)
		if got.Status != "ok" || len(got.Missing) != 0 || len(got.Drifted) != 0 {
			t.Fatalf("devmap-only receipt = %+v, want status ok with no missing/drifted", got)
		}
	})

	t.Run("partial --skill subset receipt clean and drifted", func(t *testing.T) {
		root := t.TempDir()
		sk0 := embedded[0]
		sk1 := embedded[1]
		rel0 := ".claude/skills/" + sk0.Name + "/SKILL.md"
		rel1 := ".claude/skills/" + sk1.Name + "/SKILL.md"
		devmapRel := ".claude/skills/devmap/SKILL.md"

		writeSkill(t, root, rel0, sk0.Content)
		writeSkill(t, root, rel1, sk1.Content)
		writeSkill(t, root, devmapRel, []byte("# devmap skill\n"))
		writeReceipt(t, root, map[string]string{
			rel0:      "sha256-0",
			rel1:      "sha256-1",
			devmapRel: "sha256-devmap",
		})

		got := inspectDomainSkillsDrift(root)
		if got.Status != "ok" || len(got.Missing) != 0 || len(got.Drifted) != 0 {
			t.Fatalf("clean partial subset = %+v, want ok", got)
		}

		// Modify sk0 and delete sk1 -> only those two recorded domain skills report drift.
		writeSkill(t, root, rel0, []byte("modified subset skill"))
		if err := os.Remove(filepath.Join(root, filepath.FromSlash(rel1))); err != nil {
			t.Fatal(err)
		}

		got = inspectDomainSkillsDrift(root)
		if got.Status != "drift" {
			t.Fatalf("drifted partial subset status = %q, want drift (%+v)", got.Status, got)
		}
		if len(got.Drifted) != 1 || got.Drifted[0] != rel0 {
			t.Fatalf("drifted partial subset drifted = %v, want [%s]", got.Drifted, rel0)
		}
		if len(got.Missing) != 1 || got.Missing[0] != rel1 {
			t.Fatalf("drifted partial subset missing = %v, want [%s]", got.Missing, rel1)
		}
	})

	t.Run("escaping receipt paths are rejected as drifted without reading outside root", func(t *testing.T) {
		parent := t.TempDir()
		root := filepath.Join(parent, "workspace")
		if err := os.MkdirAll(root, 0o755); err != nil {
			t.Fatal(err)
		}

		sk := embedded[0]
		// Place an exact matching skill file outside root to prove it is never read.
		outsidePath := filepath.Join(parent, sk.Name, "SKILL.md")
		if err := os.MkdirAll(filepath.Dir(outsidePath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(outsidePath, sk.Content, 0o644); err != nil {
			t.Fatal(err)
		}

		traversalRel := "../" + sk.Name + "/SKILL.md"
		absRel := filepath.ToSlash(outsidePath)
		nestedTraversalRel := ".claude/skills/../../../" + sk.Name + "/SKILL.md"
		writeReceipt(t, root, map[string]string{
			traversalRel:       "sha256-traversal",
			absRel:             "sha256-abs",
			nestedTraversalRel: "sha256-nested",
		})

		got := inspectDomainSkillsDrift(root)
		if got.Status != "drift" {
			t.Fatalf("escaping receipt status = %q, want drift (%+v)", got.Status, got)
		}
		if len(got.Missing) != 0 {
			t.Fatalf("escaping receipt missing = %v, want empty", got.Missing)
		}
		if len(got.Drifted) != 3 {
			t.Fatalf("escaping receipt drifted = %v, want 3 entries", got.Drifted)
		}
	})
}

func TestAttachInstallDiagnosticsDriftWarningRemedies(t *testing.T) {
	embedded, err := skills.Embedded.Load()
	if err != nil {
		t.Fatal(err)
	}
	lib, err := agents.Load()
	if err != nil {
		t.Fatal(err)
	}
	if len(embedded) < 2 || len(lib.Agents) == 0 || len(lib.Rules) == 0 {
		t.Fatal("expected embedded skills, agents, and rules")
	}

	root := t.TempDir()
	place := func(rel string, content []byte) {
		t.Helper()
		full := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, content, 0o644); err != nil {
			t.Fatal(err)
		}
	}

	// Set up a 2-skill receipt where 1 is modified and 1 is missing.
	skillModRel := ".claude/skills/" + embedded[0].Name + "/SKILL.md"
	skillMissRel := ".claude/skills/" + embedded[1].Name + "/SKILL.md"
	place(skillModRel, []byte("drifted skill"))
	skillsReceipt, err := json.Marshal(map[string]any{
		"schema": 1,
		"files": map[string]string{
			skillModRel:  "sha256-mod",
			skillMissRel: "sha256-miss",
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".devcouncil-skills.json"), skillsReceipt, 0o644); err != nil {
		t.Fatal(err)
	}

	// Set up agents with 1 modified agent and 1 missing rule.
	agentFiles := map[string]string{}
	for i, a := range lib.Agents {
		rel := ".agents/agents/" + a.Name + "/agent.md"
		content := a.Content
		if i == 0 {
			content = []byte("drifted agent")
		}
		place(rel, content)
		agentFiles[rel] = "sha256-agent"
	}
	for i, r := range lib.Rules {
		rel := ".agents/rules/" + r.Name + ".md"
		if i > 0 {
			place(rel, r.Content)
		}
		agentFiles[rel] = "sha256-rule"
	}
	agentsReceipt, err := json.Marshal(map[string]any{"schema": 1, "files": agentFiles})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".devcouncil-agents.json"), agentsReceipt, 0o644); err != nil {
		t.Fatal(err)
	}

	var report doctorReport
	attachInstallDiagnostics(&report, root, t.TempDir(), "")

	wantSkillsWarn := "domain skills drift: 1 missing, 1 modified (run `devcouncil skills scaffold`)"
	wantAgentsWarn := "agents drift: 1 missing, 1 modified (run `devcouncil integrate antigravity --apply`)"

	hasWarning := func(want string) bool {
		for _, w := range report.Warnings {
			if w == want {
				return true
			}
		}
		return false
	}
	if !hasWarning(wantSkillsWarn) {
		t.Errorf("warnings %q do not contain %q", report.Warnings, wantSkillsWarn)
	}
	if !hasWarning(wantAgentsWarn) {
		t.Errorf("warnings %q do not contain %q", report.Warnings, wantAgentsWarn)
	}
}

func TestInspectAgentsDriftIsReadOnlyAndDetectsDrift(t *testing.T) {
	root := t.TempDir()

	// Absent receipt -> not_installed.
	got := inspectAgentsDrift(root)
	if got.Status != "not_installed" {
		t.Fatalf("absent receipt status = %q, want not_installed", got.Status)
	}

	lib, err := agents.Load()
	if err != nil {
		t.Fatal(err)
	}
	filesMap := map[string]string{}
	for _, a := range lib.Agents {
		rel := ".agents/agents/" + a.Name + "/agent.md"
		full := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, a.Content, 0o644); err != nil {
			t.Fatal(err)
		}
		filesMap[rel] = "sha256-placeholder"
	}
	for _, r := range lib.Rules {
		rel := ".agents/rules/" + r.Name + ".md"
		full := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, r.Content, 0o644); err != nil {
			t.Fatal(err)
		}
		filesMap[rel] = "sha256-placeholder"
	}
	receiptBytes, err := json.Marshal(map[string]any{"schema": 1, "files": filesMap})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".devcouncil-agents.json"), receiptBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	// Clean match -> ok.
	got = inspectAgentsDrift(root)
	if got.Status != "ok" || len(got.Missing) != 0 || len(got.Drifted) != 0 {
		t.Fatalf("clean agents status = %+v", got)
	}

	// Delete one rule and modify one agent -> drift.
	ruleRel := ".agents/rules/" + lib.Rules[0].Name + ".md"
	if err := os.Remove(filepath.Join(root, filepath.FromSlash(ruleRel))); err != nil {
		t.Fatal(err)
	}
	agentRel := ".agents/agents/" + lib.Agents[0].Name + "/agent.md"
	agentFull := filepath.Join(root, filepath.FromSlash(agentRel))
	if err := os.WriteFile(agentFull, []byte("drifted agent"), 0o644); err != nil {
		t.Fatal(err)
	}

	got = inspectAgentsDrift(root)
	if got.Status != "drift" || len(got.Missing) != 1 || got.Missing[0] != ruleRel || len(got.Drifted) != 1 || got.Drifted[0] != agentRel {
		t.Fatalf("drifted agents = %+v", got)
	}
}

// A receipt the installer itself refuses (schema other than 1, or no files
// object) must read as corrupt, never as "ok" or as drift whose remedy is to
// run that installer. Every managed file is in place and current in each case,
// so the receipt is the only thing wrong.
func TestInspectAssetDriftRefusesReceiptsTheInstallerRefuses(t *testing.T) {
	embedded, err := skills.Embedded.Load()
	if err != nil {
		t.Fatal(err)
	}
	lib, err := agents.Load()
	if err != nil {
		t.Fatal(err)
	}
	if len(embedded) == 0 || len(lib.Agents)+len(lib.Rules) == 0 {
		t.Fatal("expected non-empty embedded skills and agents")
	}

	root := t.TempDir()
	place := func(rel string, content []byte) {
		t.Helper()
		full := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, content, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	skillFiles := map[string]string{}
	for _, sk := range embedded {
		rel := ".claude/skills/" + sk.Name + "/SKILL.md"
		place(rel, sk.Content)
		skillFiles[rel] = "sha256-placeholder"
	}
	agentFiles := map[string]string{}
	for _, a := range lib.Agents {
		rel := ".agents/agents/" + a.Name + "/agent.md"
		place(rel, a.Content)
		agentFiles[rel] = "sha256-placeholder"
	}
	for _, r := range lib.Rules {
		rel := ".agents/rules/" + r.Name + ".md"
		place(rel, r.Content)
		agentFiles[rel] = "sha256-placeholder"
	}

	kinds := []struct {
		name    string
		receipt string
		files   map[string]string
		inspect func(string) *assetDriftReport
		warning string
	}{
		{"skills", ".devcouncil-skills.json", skillFiles, inspectDomainSkillsDrift, "domain skills receipt corrupt: "},
		{"agents", ".devcouncil-agents.json", agentFiles, inspectAgentsDrift, "agents receipt corrupt: "},
	}
	cases := []struct {
		name    string
		receipt func(files map[string]string) map[string]any
		want    string
	}{
		{"newer schema", func(f map[string]string) map[string]any { return map[string]any{"schema": 2, "files": f} }, "unsupported receipt schema 2 (want 1)"},
		{"zero schema", func(f map[string]string) map[string]any { return map[string]any{"schema": 0, "files": f} }, "unsupported receipt schema 0 (want 1)"},
		{"no schema", func(f map[string]string) map[string]any { return map[string]any{"files": f} }, "receipt has no schema (want 1)"},
		{"no files", func(map[string]string) map[string]any { return map[string]any{"schema": 1} }, `receipt has no "files" object`},
		{"null files", func(map[string]string) map[string]any { return map[string]any{"schema": 1, "files": nil} }, `receipt has no "files" object`},
	}
	for _, kind := range kinds {
		receiptPath := filepath.Join(root, kind.receipt)
		write := func(doc map[string]any) {
			t.Helper()
			raw, err := json.Marshal(doc)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(receiptPath, raw, 0o644); err != nil {
				t.Fatal(err)
			}
		}

		// The fixture is clean under a receipt the installer accepts.
		write(map[string]any{"schema": 1, "files": kind.files})
		if got := kind.inspect(root); got.Status != "ok" {
			t.Fatalf("%s: valid receipt = %+v, want ok", kind.name, got)
		}

		for _, tc := range cases {
			write(tc.receipt(kind.files))
			got := kind.inspect(root)
			if got.Status != "corrupt" || got.Error != tc.want {
				t.Errorf("%s/%s: status = %q, error = %q; want corrupt, %q", kind.name, tc.name, got.Status, got.Error, tc.want)
			}
			if len(got.Missing) != 0 || len(got.Drifted) != 0 {
				t.Errorf("%s/%s: a refused receipt still listed drift: %+v", kind.name, tc.name, got)
			}
		}

		// Doctor says so, by name, instead of reporting the assets as fine.
		write(map[string]any{"schema": 2, "files": kind.files})
		var report doctorReport
		attachInstallDiagnostics(&report, root, t.TempDir(), "")
		want := kind.warning + "unsupported receipt schema 2 (want 1)"
		found := false
		for _, w := range report.Warnings {
			if w == want {
				found = true
			}
		}
		if !found {
			t.Errorf("%s: doctor warnings %q do not include %q", kind.name, report.Warnings, want)
		}

		// Leave a valid receipt behind so the other kind is judged alone.
		write(map[string]any{"schema": 1, "files": kind.files})
	}

	// An empty files object is still a receipt the installer accepts.
	if err := os.WriteFile(filepath.Join(root, ".devcouncil-skills.json"), []byte(`{"schema":1,"files":{}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := inspectDomainSkillsDrift(root); got.Status != "ok" {
		t.Fatalf("empty skills receipt = %+v, want ok", got)
	}
	if err := os.WriteFile(filepath.Join(root, ".devcouncil-agents.json"), []byte(`{"schema":1,"files":{}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := inspectAgentsDrift(root); got.Status != "ok" {
		t.Fatalf("empty agents receipt with current files = %+v, want ok", got)
	}
}

func TestDoctorReadsReadOnlyStoreWithoutMutatingDatabase(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("0444 read-only file test is POSIX-specific")
	}
	if os.Geteuid() == 0 {
		t.Skip("root bypasses 0444 permissions")
	}

	dcstoreBin := filepath.Join("..", "..", "..", "..", "rust", "target", "debug", "dcstore")
	absDcstore, err := filepath.Abs(dcstoreBin)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(absDcstore); err != nil {
		t.Skipf("debug dcstore binary not built at %s: %v", absDcstore, err)
	}

	root := t.TempDir()
	dbPath := filepath.Join(root, ".devcouncil", "state.sqlite")
	if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
		t.Fatal(err)
	}

	// Seed the database with a writing command so it has a valid schema.
	seed := exec.Command(absDcstore, "--db", dbPath, "local-repository")
	if out, err := seed.CombinedOutput(); err != nil {
		t.Fatalf("seed dcstore failed: %v\n%s", err, out)
	}
	// Remove any WAL/SHM sidecars if present, then make DB read-only.
	_ = os.Remove(dbPath + "-wal")
	_ = os.Remove(dbPath + "-shm")
	if err := os.Chmod(dbPath, 0o444); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chmod(dbPath, 0o644) })

	before, err := os.Stat(dbPath)
	if err != nil {
		t.Fatal(err)
	}

	t.Setenv("PATH", filepath.Dir(absDcstore)+string(os.PathListSeparator)+os.Getenv("PATH"))
	report := inspectStore(root, false)
	if !report.OK {
		t.Fatalf("inspectStore on read-only DB failed: problems=%v", report.Problems)
	}

	after, err := os.Stat(dbPath)
	if err != nil {
		t.Fatal(err)
	}
	if !before.ModTime().Equal(after.ModTime()) || before.Size() != after.Size() {
		t.Fatalf("read-only DB was mutated: mtime %v->%v, size %d->%d",
			before.ModTime(), after.ModTime(), before.Size(), after.Size())
	}
}
