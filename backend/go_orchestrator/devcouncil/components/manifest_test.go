package components

import (
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
)

func TestManifestContractFixtureRoundTrips(t *testing.T) {
	root := repoRoot(t)
	raw, err := os.ReadFile(filepath.Join(root, "testdata", "install-manifest-contract.json"))
	if err != nil {
		t.Fatalf("read contract fixture: %v", err)
	}
	var m Manifest
	if err := json.Unmarshal(raw, &m); err != nil {
		t.Fatalf("unmarshal contract fixture: %v", err)
	}
	if m.SchemaVersion != ManifestSchemaVersion {
		t.Fatalf("schema_version = %d, want %d", m.SchemaVersion, ManifestSchemaVersion)
	}
	if m.Prefix != "/home/user/.local" {
		t.Fatalf("prefix = %q", m.Prefix)
	}
	if got := m.Binaries["devmap"].SHA256; len(got) != 64 {
		t.Fatalf("devmap sha256 = %q", got)
	}
	if got := m.Binaries["host"].Aliases; len(got) != 2 || got[0] != "devc" || got[1] != "dev" {
		t.Fatalf("host aliases = %v", got)
	}
	ws, ok := m.Workspaces["/home/user/work/app"]
	if !ok || len(ws.SkillsHashes) != 1 || len(ws.AgentsHashes) != 1 {
		t.Fatalf("workspace = %+v", ws)
	}
	if len(m.HostConfigs) != 1 || len(m.Plugins) != 1 {
		t.Fatalf("host_configs=%d plugins=%d", len(m.HostConfigs), len(m.Plugins))
	}

	// Round-trip through JSON and verify identical semantic structure.
	encoded, err := json.Marshal(m)
	if err != nil {
		t.Fatal(err)
	}
	var rt Manifest
	if err := json.Unmarshal(encoded, &rt); err != nil {
		t.Fatal(err)
	}
	if rt.SchemaVersion != m.SchemaVersion || rt.Prefix != m.Prefix ||
		rt.Binaries["devmap"].SHA256 != m.Binaries["devmap"].SHA256 ||
		rt.Plugins["claude-code:/home/user/.claude/plugins/cache/devcouncil/devmap/0.2.5"].ContentSHA256 !=
			m.Plugins["claude-code:/home/user/.claude/plugins/cache/devcouncil/devmap/0.2.5"].ContentSHA256 {
		t.Fatalf("round-trip mismatch: %+v", rt)
	}
}

func TestLoadManifestMigratesLegacyComponentsJSONReadOnly(t *testing.T) {
	prefix := t.TempDir()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	devmapBin := filepath.Join(bindir, rustBinaryName("devmap"))
	if err := os.WriteFile(devmapBin, []byte("devmap-bytes"), 0o755); err != nil {
		t.Fatal(err)
	}
	legacyDir := filepath.Join(prefix, "share", "devcouncil")
	if err := os.MkdirAll(legacyDir, 0o755); err != nil {
		t.Fatal(err)
	}
	legacy := State{
		Version: 1,
		Prefix:  prefix,
		Installed: map[string]InstallRec{
			"devmap": {Binary: devmapBin, At: "2026-01-01T00:00:00Z", Origin: Origin{Source: PublicGit, Ref: "tag v0.2.5"}},
		},
		Disabled: []string{"dcgrep"},
	}
	data, _ := json.MarshalIndent(legacy, "", "  ")
	if err := os.WriteFile(filepath.Join(legacyDir, "components.json"), data, 0o644); err != nil {
		t.Fatal(err)
	}

	m, err := LoadManifest(prefix)
	if err != nil {
		t.Fatalf("LoadManifest: %v", err)
	}
	// Read-only guarantee: install-manifest.json must NOT be created by LoadManifest.
	if _, err := os.Stat(ManifestPath(prefix)); !os.IsNotExist(err) {
		t.Fatalf("LoadManifest mutated disk by creating install-manifest.json")
	}
	rec, ok := m.Binaries["devmap"]
	if !ok {
		t.Fatalf("devmap not migrated: %+v", m.Binaries)
	}
	wantDigest, _ := FileSHA256(devmapBin)
	if rec.SHA256 != wantDigest {
		t.Fatalf("sha256 = %q, want %q", rec.SHA256, wantDigest)
	}
	if len(m.Disabled) != 1 || m.Disabled[0] != "dcgrep" {
		t.Fatalf("disabled = %v", m.Disabled)
	}
}

func TestMigrateWorkspaceReceiptsReadsSkillsAndAgentsWithoutMutating(t *testing.T) {
	ws := t.TempDir()
	skillsJSON := `{"schema":1,"files":{".claude/skills/foo/SKILL.md":"aaaa"}}`
	agentsJSON := `{"schema":1,"files":{".agents/devcouncil.md":"bbbb"}}`
	if err := os.WriteFile(filepath.Join(ws, ".devcouncil-skills.json"), []byte(skillsJSON), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(ws, ".devcouncil-agents.json"), []byte(agentsJSON), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(ws, ".devcouncil-integrate-cursor.json"), []byte(`{}`), 0o644); err != nil {
		t.Fatal(err)
	}

	m := emptyManifest(t.TempDir())
	changed, err := MigrateWorkspaceReceipts(&m, ws)
	if err != nil {
		t.Fatal(err)
	}
	if !changed {
		t.Fatal("expected changed=true on first migration")
	}
	abs, _ := filepath.Abs(ws)
	rec := m.Workspaces[abs]
	if rec.SkillsHashes[".claude/skills/foo/SKILL.md"] != "aaaa" {
		t.Fatalf("skills_hashes = %+v", rec.SkillsHashes)
	}
	if rec.AgentsHashes[".agents/devcouncil.md"] != "bbbb" {
		t.Fatalf("agents_hashes = %+v", rec.AgentsHashes)
	}
	if len(rec.Hosts) != 1 || rec.Hosts[0] != "cursor" {
		t.Fatalf("hosts = %v", rec.Hosts)
	}
	// Legacy files untouched.
	if got, _ := os.ReadFile(filepath.Join(ws, ".devcouncil-skills.json")); string(got) != skillsJSON {
		t.Fatalf("legacy skills receipt modified")
	}
	if got, _ := os.ReadFile(filepath.Join(ws, ".devcouncil-agents.json")); string(got) != agentsJSON {
		t.Fatalf("legacy agents receipt modified")
	}
}

func TestConcurrentSaveManifestLeavesValidJSON(t *testing.T) {
	prefix := t.TempDir()
	ids := []string{"host", "devmap", "dcstore", "dcverify", "dcgrep", "dcredact"}
	var wg sync.WaitGroup
	for i := 0; i < 24; i++ {
		wg.Add(1)
		id := ids[i%len(ids)]
		go func() {
			defer wg.Done()
			m, err := LoadManifest(prefix)
			if err != nil {
				return
			}
			m.RecordBinary(id, filepath.Join(prefix, "bin", id), "0.2.5", Origin{})
			_ = SaveManifest(m)
		}()
	}
	wg.Wait()
	data, err := os.ReadFile(ManifestPath(prefix))
	if err != nil {
		t.Fatal(err)
	}
	var parsed Manifest
	if err := json.Unmarshal(data, &parsed); err != nil {
		t.Fatalf("torn manifest JSON after concurrent saves: %v\n%s", err, data)
	}
}

func TestConvergeDryRunMutatesNothingAndApplyIsIdempotent(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("symlink alias test")
	}
	prefix := t.TempDir()
	home := t.TempDir()
	ws := t.TempDir()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(bindir, "devcouncil"), []byte("host-bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	// Plant a sibling Claude profile plugin cache to verify content digest tracking.
	pluginDir := filepath.Join(home, ".claude-sibling", "plugins", "cache", "devcouncil", "devmap", "0.2.5")
	if err := os.MkdirAll(filepath.Join(pluginDir, "hooks"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "hooks", "hooks.json"), []byte(`{"hooks":{}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, ".mcp.json"), []byte(`{"mcpServers":{}}`), 0o644); err != nil {
		t.Fatal(err)
	}

	// Dry-run must plan changes without creating manifest or aliases.
	dry, err := Converge(ConvergeOptions{
		Prefix:     prefix,
		DryRun:     true,
		Workspaces: []string{ws},
		HomeDir:    home,
	})
	if err != nil {
		t.Fatalf("dry-run converge: %v", err)
	}
	if !dry.Changed || !dry.DryRun {
		t.Fatalf("dry-run report = %+v", dry)
	}
	if _, err := os.Stat(ManifestPath(prefix)); !os.IsNotExist(err) {
		t.Fatal("dry-run created install-manifest.json")
	}
	if _, err := os.Lstat(filepath.Join(bindir, "dev")); !os.IsNotExist(err) {
		t.Fatal("dry-run created dev alias")
	}

	// Apply converges binaries, aliases, workspace, and sibling Claude profile.
	applied, err := Converge(ConvergeOptions{
		Prefix:     prefix,
		Workspaces: []string{ws},
		HomeDir:    home,
	})
	if err != nil {
		t.Fatalf("apply converge: %v", err)
	}
	if !applied.Changed || !applied.OK {
		t.Fatalf("apply report = %+v", applied)
	}
	if _, err := os.Stat(ManifestPath(prefix)); err != nil {
		t.Fatalf("manifest not written: %v", err)
	}
	if target, err := os.Readlink(filepath.Join(bindir, "dev")); err != nil || target != "devcouncil" {
		t.Fatalf("dev alias = %q, err=%v", target, err)
	}
	m, err := LoadManifest(prefix)
	if err != nil {
		t.Fatal(err)
	}
	if len(m.Plugins) != 1 {
		t.Fatalf("expected 1 sibling plugin digest recorded, got %+v", m.Plugins)
	}

	// Second converge must be idempotent (Changed == false, no actions).
	second, err := Converge(ConvergeOptions{
		Prefix:     prefix,
		Workspaces: []string{ws},
		HomeDir:    home,
	})
	if err != nil {
		t.Fatalf("second converge: %v", err)
	}
	if second.Changed || len(second.Actions) != 0 {
		t.Fatalf("second converge was not idempotent: %+v", second)
	}
}

func TestUnixHostBuildStagesAndFailsHealthCheckWithoutReplacingOldBinary(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("unix host staging test")
	}
	src := checkout(t)
	prefix := t.TempDir()
	oldHost := filepath.Join(prefix, "bin", "devcouncil")
	if err := os.MkdirAll(filepath.Dir(oldHost), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(oldHost, []byte("old-working-host"), 0o755); err != nil {
		t.Fatal(err)
	}
	cs, _ := Resolve([]string{"host"})
	err := Install(cs, Options{
		Prefix:     prefix,
		SourceRoot: src,
		Runner:     &fakeRunner{},
		Prober:     failingProber{},
		LookPath:   noPath,
		CgoEnv:     func(string) ([]string, error) { return []string{"CGO_LDFLAGS=-L/engine"}, nil },
	})
	if err == nil || !strings.Contains(err.Error(), "health-check host") {
		t.Fatalf("expected host health-check failure, got %v", err)
	}
	if got, _ := os.ReadFile(oldHost); string(got) != "old-working-host" {
		t.Fatalf("unhealthy host replaced old binary: %q", got)
	}
}

func TestRemoteCargoInstallStagesHealthChecksAndInstallsAliases(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("unix symlink alias test")
	}
	noCheckoutEnv(t)
	prefix := t.TempDir()
	oldDevmap := plant(t, prefix, "devmap", "old-working-devmap")
	cs, _ := Resolve([]string{"devmap"})

	// Unhealthy remote install must keep old binary intact.
	err := Install(cs, Options{
		Prefix:   prefix,
		Runner:   &fakeRunner{},
		Prober:   failingProber{},
		LookPath: noPath,
	})
	if err == nil {
		t.Fatal("expected remote health-check failure")
	}
	if got, _ := os.ReadFile(oldDevmap); string(got) != "old-working-devmap" {
		t.Fatalf("unhealthy remote cargo install replaced old binary: %q", got)
	}

	// Healthy remote install swaps atomically and installs devc-map/dc-map aliases.
	if err := Install(cs, Options{
		Prefix:    prefix,
		Runner:    &fakeRunner{},
		Prober:    healthyProber{},
		LookPath:  noPath,
		NoRefresh: true,
	}); err != nil {
		t.Fatalf("healthy remote install: %v", err)
	}
	if got, _ := os.ReadFile(oldDevmap); !strings.Contains(string(got), "remote devmap") {
		t.Fatalf("installed binary = %q", got)
	}
	for _, alias := range []string{"devc-map", "dc-map"} {
		if target, err := os.Readlink(filepath.Join(prefix, "bin", alias)); err != nil || target != "devmap" {
			t.Fatalf("alias %s = %q, err=%v", alias, target, err)
		}
	}
}
