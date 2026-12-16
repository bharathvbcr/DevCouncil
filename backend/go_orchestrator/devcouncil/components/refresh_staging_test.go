package components

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// Req 1: Unix host builds are staged in a temp dir and swapped atomically,
// so a failed build never corrupts or truncates the existing host binary.
func TestHostBuildStagesOutsidePrefixAndPreservesExistingOnFailure(t *testing.T) {
	src := t.TempDir()
	if err := osMkdirCheckout(src); err != nil {
		t.Fatal(err)
	}
	prefix := t.TempDir()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	existing := filepath.Join(bindir, hostBinaryName())
	if err := os.WriteFile(existing, []byte("previous good host"), 0o755); err != nil {
		t.Fatal(err)
	}

	engine := func(string) ([]string, error) { return []string{"CGO_LDFLAGS=-L/engine"}, nil }
	cs, err := Resolve([]string{"host"})
	if err != nil {
		t.Fatal(err)
	}

	// Failing build must leave the existing host binary untouched.
	failRun := &failingRunner{failSubstr: "go build"}
	if err := Install(cs, Options{Prefix: prefix, SourceRoot: src, Runner: failRun, CgoEnv: engine, LookPath: noPath, NoRefresh: true}); err == nil {
		t.Fatal("expected build failure")
	}
	got, err := os.ReadFile(existing)
	if err != nil || string(got) != "previous good host" {
		t.Fatalf("existing host binary corrupted on failed build: %q, %v", got, err)
	}

	// Successful build must stage outside bindir and swap into place.
	okRun := &fakeRunner{}
	if err := Install(cs, Options{Prefix: prefix, SourceRoot: src, Runner: okRun, CgoEnv: engine, LookPath: noPath, NoRefresh: true}); err != nil {
		t.Fatal(err)
	}
	if len(okRun.calls) == 0 || !strings.HasPrefix(okRun.calls[0], "go build -o ") {
		t.Fatalf("unexpected calls: %v", okRun.calls)
	}
	if strings.Contains(okRun.calls[0], existing) {
		t.Fatalf("go build wrote directly to live binary instead of staging: %s", okRun.calls[0])
	}
	got, err = os.ReadFile(existing)
	if err != nil || string(got) != "fake host build" {
		t.Fatalf("installed host binary = %q, %v", got, err)
	}
	for _, alias := range []string{"devc", "dev"} {
		aliasPath := filepath.Join(bindir, alias)
		if runtime.GOOS == "windows" {
			aliasPath += ".exe"
		}
		if _, err := os.Lstat(aliasPath); err != nil {
			t.Errorf("host alias %s missing: %v", aliasPath, err)
		}
	}
}

// Req 2: Remote cargo install stages in a temp --root, health-checks before
// swapping, leaves the previous binary untouched on probe failure, and
// refreshes component aliases on success.
func TestRemoteCargoInstallStagesHealthChecksAndCreatesAliases(t *testing.T) {
	noCheckoutEnv(t)
	prefix := t.TempDir()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	live := filepath.Join(bindir, rustBinaryName("devmap"))
	if err := os.WriteFile(live, []byte("previous good devmap"), 0o755); err != nil {
		t.Fatal(err)
	}

	cs, err := Resolve([]string{"devmap"})
	if err != nil {
		t.Fatal(err)
	}

	// Unhealthy staged binary must not overwrite the live binary.
	r := &fakeRunner{}
	err = Install(cs, Options{
		Prefix:    prefix,
		Runner:    r,
		Prober:    failingProber{},
		LookPath:  noPath,
		NoRefresh: true,
	})
	if err == nil {
		t.Fatal("expected health check failure")
	}
	got, readErr := os.ReadFile(live)
	if readErr != nil || string(got) != "previous good devmap" {
		t.Fatalf("live binary overwritten after failed health check: %q, %v", got, readErr)
	}

	// Healthy staged binary swaps into place and creates aliases.
	r = &fakeRunner{}
	if err := Install(cs, Options{
		Prefix:    prefix,
		Runner:    r,
		Prober:    healthyProber{},
		LookPath:  noPath,
		NoRefresh: true,
	}); err != nil {
		t.Fatal(err)
	}
	if len(r.calls) != 1 || !strings.Contains(r.calls[0], ".devcouncil-remote-stage-") {
		t.Fatalf("expected cargo install to stage in temp --root, got %v", r.calls)
	}
	got, readErr = os.ReadFile(live)
	if readErr != nil || string(got) != "remote devmap" {
		t.Fatalf("installed binary = %q, %v", got, readErr)
	}
	for _, alias := range []string{"devc-map", "dc-map"} {
		aliasPath := filepath.Join(bindir, alias)
		if runtime.GOOS == "windows" {
			aliasPath += ".exe"
		}
		if _, err := os.Lstat(aliasPath); err != nil {
			t.Errorf("alias %s missing after remote install: %v", aliasPath, err)
		}
	}
}

// Req 3: Post-install refresh runs by default and is skipped by --no-refresh.
func TestPostInstallRefreshRunsByDefaultAndRespectsNoRefresh(t *testing.T) {
	noCheckoutEnv(t)
	prefix := t.TempDir()
	called := 0
	refreshHook := func(string, Options) RefreshReport {
		called++
		return RefreshReport{Refreshed: []string{"test-asset"}}
	}

	// Default: refresh runs.
	code := runInstall([]string{"devmap", "--prefix", prefix}, Options{
		Runner:      &fakeRunner{},
		Prober:      healthyProber{},
		LookPath:    noPath,
		RefreshFunc: refreshHook,
	})
	if code != 0 {
		t.Fatalf("default install exit = %d, want 0", code)
	}
	if called != 1 {
		t.Fatalf("refresh called %d times, want 1", called)
	}

	// --no-refresh: refresh skipped.
	code = runInstall([]string{"devmap", "--prefix", prefix, "--no-refresh"}, Options{
		Runner:      &fakeRunner{},
		Prober:      healthyProber{},
		LookPath:    noPath,
		RefreshFunc: refreshHook,
	})
	if code != 0 {
		t.Fatalf("--no-refresh install exit = %d, want 0", code)
	}
	if called != 1 {
		t.Fatalf("refresh was invoked despite --no-refresh (called=%d)", called)
	}
}

func installRealDevmapInPrefix(t *testing.T, prefix string) string {
	t.Helper()
	realBin := testsupport.Devmap(t)
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	dst := filepath.Join(bindir, rustBinaryName("devmap"))
	// Copy rather than symlink so devmap's canonical current_exe() lives
	// outside the DevCouncil checkout (matching a real install prefix).
	raw, err := os.ReadFile(realBin)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(dst, raw, 0o755); err != nil {
		t.Fatal(err)
	}
	return dst
}

func sha256HexBytes(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

// Req 3: Refresh discovery only targets assets with existing receipts/markers
// and delegates Claude plugin refresh to devmap-cli across sibling ~/.claude-* profiles.
func TestRefreshDiscoveryIsStrictlyScopedToRecordedAssets(t *testing.T) {
	root := t.TempDir()
	home := t.TempDir()
	t.Setenv("CLAUDE_CONFIG_DIR", "")
	t.Setenv("HOME", home)

	// Empty workspace -> nothing discovered.
	if hosts := recordedIntegrateHosts(root); len(hosts) != 0 {
		t.Fatalf("unexpected hosts in empty root: %v", hosts)
	}

	// Valid receipt for claude; corrupt receipt for cursor should be ignored.
	if err := os.WriteFile(filepath.Join(root, ".devcouncil-integrate-claude.json"),
		[]byte(`{"schema":1,"host":"claude"}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".devcouncil-integrate-cursor.json"),
		[]byte(`not json`), 0o644); err != nil {
		t.Fatal(err)
	}
	hosts := recordedIntegrateHosts(root)
	if len(hosts) != 1 || hosts[0] != "claude" {
		t.Fatalf("recordedIntegrateHosts = %v, want [claude]", hosts)
	}

	prefix := t.TempDir()
	devmapPath := installRealDevmapInPrefix(t, prefix)

	// Managed in-place marketplace registered in a sibling ~/.claude-work profile.
	marketplace := filepath.Join(home, "my-devmap-marketplace")
	cmd := exec.Command(devmapPath, "claude", "plugin", "--out", marketplace)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("seed marketplace with devmap claude plugin: %v\n%s", err, out)
	}
	// Corrupt plugin.json version so we can observe the refresh rewriting it.
	manifestPath := filepath.Join(marketplace, "devmap", ".claude-plugin", "plugin.json")
	rawManifest, err := os.ReadFile(manifestPath)
	if err != nil {
		t.Fatal(err)
	}
	var manifest map[string]any
	if err := json.Unmarshal(rawManifest, &manifest); err != nil {
		t.Fatal(err)
	}
	origVersion, _ := manifest["version"].(string)
	manifest["version"] = "0.0.1-stale"
	staleManifest, _ := json.MarshalIndent(manifest, "", "  ")
	if err := os.WriteFile(manifestPath, staleManifest, 0o644); err != nil {
		t.Fatal(err)
	}

	knownDir := filepath.Join(home, ".claude-work", "plugins")
	if err := os.MkdirAll(knownDir, 0o755); err != nil {
		t.Fatal(err)
	}
	knownJSON, _ := json.Marshal(map[string]any{
		"devmap-local": map[string]any{
			"source": map[string]any{
				"source": "directory",
				"path":   marketplace,
			},
			"installLocation": marketplace,
		},
	})
	if err := os.WriteFile(filepath.Join(knownDir, "known_marketplaces.json"), knownJSON, 0o644); err != nil {
		t.Fatal(err)
	}
	// Since #439 devmap probes an in-place marketplace only for a profile
	// that enables the plugin or records an install; this one enables it.
	settingsJSON, _ := json.Marshal(map[string]any{
		"enabledPlugins": map[string]any{"devmap@devmap-local": true},
	})
	if err := os.WriteFile(filepath.Join(home, ".claude-work", "settings.json"), settingsJSON, 0o644); err != nil {
		t.Fatal(err)
	}

	// Stale cached LoadOrigin::InstallRecord install in a sibling ~/.claude-cached profile.
	cachedPlugins := filepath.Join(home, ".claude-cached", "plugins")
	cachedDir := filepath.Join(cachedPlugins, "cache", "devmap-local", "devmap", "0.0.1-old")
	if err := os.MkdirAll(filepath.Join(cachedDir, "hooks"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cachedDir, "hooks", "hooks.json"), []byte(`{}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cachedDir, ".mcp.json"), []byte(`{}`), 0o644); err != nil {
		t.Fatal(err)
	}
	installedJSON, _ := json.Marshal(map[string]any{
		"plugins": map[string]any{
			"devmap@devmap-local": []map[string]any{
				{"installPath": cachedDir},
			},
		},
	})
	installedPath := filepath.Join(cachedPlugins, "installed_plugins.json")
	if err := os.WriteFile(installedPath, installedJSON, 0o644); err != nil {
		t.Fatal(err)
	}

	report := refreshInstalledAssets(prefix, Options{
		LookPath:    noPath,
		RefreshRoot: t.TempDir(), // empty root so only Claude plugin runs
		RefreshHome: home,
	})
	if len(report.Errors) != 0 {
		t.Fatalf("unexpected refresh errors: %v", report.Errors)
	}
	foundRefreshed := false
	for _, r := range report.Refreshed {
		if strings.HasPrefix(r, "claude-plugin:") {
			foundRefreshed = true
			break
		}
	}
	if !foundRefreshed {
		t.Fatalf("expected claude-plugin refresh entry, got refreshed=%v notes=%v", report.Refreshed, report.Notes)
	}

	// In-place marketplace manifest should be restored to current binary version.
	afterRaw, err := os.ReadFile(manifestPath)
	if err != nil {
		t.Fatal(err)
	}
	var afterManifest map[string]any
	if err := json.Unmarshal(afterRaw, &afterManifest); err != nil {
		t.Fatal(err)
	}
	if afterManifest["version"] != origVersion {
		t.Fatalf("refreshed plugin.json version = %v, want %q", afterManifest["version"], origVersion)
	}

	// Cached plugin should emit a note mentioning claude plugin update and leave installed_plugins.json untouched.
	foundCachedNote := false
	for _, note := range report.Notes {
		if strings.Contains(note, "claude plugin update") && strings.Contains(note, "0.0.1-old") {
			foundCachedNote = true
			break
		}
	}
	if !foundCachedNote {
		t.Fatalf("expected stale cached plugin note, got notes=%v", report.Notes)
	}
	afterInstalled, err := os.ReadFile(installedPath)
	if err != nil || string(afterInstalled) != string(installedJSON) {
		t.Fatalf("installed_plugins.json was mutated during refresh")
	}
}

// Verify post-install refresh in a DevMap-only repo uses valid devmap flags,
// writes zero DevCouncil domain skills, and leaves unrecorded skill dirs untouched.
func TestRefreshSkillsIsReceiptScopedAndLeavesUnrecordedDirsUntouched(t *testing.T) {
	prefix := t.TempDir()
	devmapPath := installRealDevmapInPrefix(t, prefix)
	root := t.TempDir()
	home := t.TempDir()
	t.Setenv("CLAUDE_CONFIG_DIR", "")
	t.Setenv("HOME", home)

	// Install DevMap skills ONLY under .claude/skills.
	cmd := exec.Command(devmapPath, "skills", "install", "--project-root", root, "--destination", ".claude/skills")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("seed devmap skills: %v\n%s", err, out)
	}

	// Create unrelated .cursor/skills and .agents/skills directories on disk.
	for _, dir := range []string{".cursor/skills/custom", ".agents/skills/custom"} {
		full := filepath.Join(root, filepath.FromSlash(dir))
		if err := os.MkdirAll(full, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(full, "SKILL.md"), []byte("user authored\n"), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	// Simulate a stale DevMap skill file whose receipt hash matches the stale content.
	staleRel := ".claude/skills/devmap/SKILL.md"
	stalePath := filepath.Join(root, filepath.FromSlash(staleRel))
	origBytes, err := os.ReadFile(stalePath)
	if err != nil {
		t.Fatal(err)
	}
	staleBytes := []byte("stale devmap skill\n")
	if err := os.WriteFile(stalePath, staleBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	receiptPath := filepath.Join(root, ".devcouncil-skills.json")
	var receipt struct {
		Schema int               `json:"schema"`
		Files  map[string]string `json:"files"`
	}
	rawReceipt, err := os.ReadFile(receiptPath)
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(rawReceipt, &receipt); err != nil {
		t.Fatal(err)
	}
	receipt.Files[staleRel] = sha256HexBytes(staleBytes)
	updatedReceipt, _ := json.MarshalIndent(receipt, "", "  ")
	if err := os.WriteFile(receiptPath, updatedReceipt, 0o644); err != nil {
		t.Fatal(err)
	}

	report := refreshInstalledAssets(prefix, Options{
		LookPath:    noPath,
		RefreshRoot: root,
		RefreshHome: home,
	})
	if len(report.Errors) != 0 {
		t.Fatalf("unexpected refresh errors: %v", report.Errors)
	}
	for _, r := range report.Refreshed {
		if r == "skills:domain" {
			t.Fatalf("DevMap-only repo unexpectedly refreshed domain skills: %v", report.Refreshed)
		}
	}

	// Recorded DevMap skill should be refreshed back to embedded content.
	refreshedBytes, err := os.ReadFile(stalePath)
	if err != nil || string(refreshedBytes) != string(origBytes) {
		t.Fatalf("recorded DevMap skill was not refreshed (len=%d, want %d)", len(refreshedBytes), len(origBytes))
	}

	// Zero DevCouncil domain skills should be written.
	domainSkills, err := skills.Embedded.Load()
	if err != nil {
		t.Fatal(err)
	}
	for _, sk := range domainSkills {
		for _, dest := range []string{".claude/skills", ".cursor/skills", ".agents/skills"} {
			p := filepath.Join(root, filepath.FromSlash(dest), sk.Name, "SKILL.md")
			if _, err := os.Stat(p); !os.IsNotExist(err) {
				t.Fatalf("unexpected domain skill written in DevMap-only repo: %s", p)
			}
		}
	}

	// Unrecorded .cursor/skills and .agents/skills must not receive DevMap skills.
	for _, dest := range []string{".cursor/skills", ".agents/skills"} {
		if _, err := os.Stat(filepath.Join(root, filepath.FromSlash(dest), "devmap", "SKILL.md")); !os.IsNotExist(err) {
			t.Fatalf("unrecorded destination %s received DevMap skills", dest)
		}
	}
}

// Verify post-install refresh skips .claude/skills DevMap writes when an enabled
// Claude plugin already ships DevMap skills.
func TestRefreshSkillsSkipsClaudeSkillsBesideEnabledPlugin(t *testing.T) {
	prefix := t.TempDir()
	devmapPath := installRealDevmapInPrefix(t, prefix)
	root := t.TempDir()
	home := t.TempDir()
	t.Setenv("CLAUDE_CONFIG_DIR", "")
	t.Setenv("HOME", home)

	// Set up an enabled in-place Claude plugin under home/.claude.
	marketplace := filepath.Join(home, "devmap-marketplace")
	cmd := exec.Command(devmapPath, "claude", "plugin", "--out", marketplace)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("seed marketplace: %v\n%s", err, out)
	}
	claudeDir := filepath.Join(home, ".claude")
	pluginsDir := filepath.Join(claudeDir, "plugins")
	if err := os.MkdirAll(pluginsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	knownJSON, _ := json.Marshal(map[string]any{
		"devmap-local": map[string]any{
			"source":          map[string]any{"source": "directory", "path": marketplace},
			"installLocation": marketplace,
		},
	})
	if err := os.WriteFile(filepath.Join(pluginsDir, "known_marketplaces.json"), knownJSON, 0o644); err != nil {
		t.Fatal(err)
	}
	settingsJSON, _ := json.Marshal(map[string]any{
		"enabledPlugins": map[string]bool{
			"devmap@devmap-local": true,
		},
	})
	if err := os.WriteFile(filepath.Join(claudeDir, "settings.json"), settingsJSON, 0o644); err != nil {
		t.Fatal(err)
	}

	// Seed a receipt recording DevMap skills in both .claude/skills and .cursor/skills,
	// then remove .claude/skills/devmap/SKILL.md so we verify refresh does NOT re-create it.
	seedCmd := exec.Command(devmapPath, "skills", "install", "--project-root", root,
		"--destination", ".claude/skills", "--destination", ".cursor/skills")
	if out, err := seedCmd.CombinedOutput(); err != nil {
		t.Fatalf("seed devmap skills: %v\n%s", err, out)
	}
	claudeSkill := filepath.Join(root, ".claude", "skills", "devmap", "SKILL.md")
	if err := os.Remove(claudeSkill); err != nil {
		t.Fatal(err)
	}

	report := refreshInstalledAssets(prefix, Options{
		LookPath:    noPath,
		RefreshRoot: root,
		RefreshHome: home,
	})
	if len(report.Errors) != 0 {
		t.Fatalf("unexpected refresh errors: %v", report.Errors)
	}
	if _, err := os.Stat(claudeSkill); !os.IsNotExist(err) {
		t.Fatalf("refresh recreated duplicate .claude/skills file beside enabled Claude plugin: %s", claudeSkill)
	}
	foundSkipNote := false
	for _, note := range report.Notes {
		if strings.Contains(note, ".claude/skills") && strings.Contains(note, "Claude plugin") {
			foundSkipNote = true
			break
		}
	}
	if !foundSkipNote {
		t.Fatalf("expected skip note for .claude/skills, got notes=%v", report.Notes)
	}
}

// Verify domain skills are refreshed only for destinations recorded with domain
// skills in `.devcouncil-skills.json` and never widened to other directories.
func TestRefreshDomainSkillsOnlyForRecordedDomainDestinations(t *testing.T) {
	prefix := t.TempDir()
	devmapPath := installRealDevmapInPrefix(t, prefix)
	root := t.TempDir()
	home := t.TempDir()
	t.Setenv("CLAUDE_CONFIG_DIR", "")
	t.Setenv("HOME", home)

	loaded, err := skills.Embedded.Load()
	if err != nil {
		t.Fatal(err)
	}
	if len(loaded) == 0 {
		t.Fatal("expected embedded domain skills")
	}

	// Scaffold domain skills ONLY into .cursor/skills.
	if _, err := skills.Scaffold(skills.Options{
		Root:         root,
		Skills:       loaded,
		Destinations: []string{".cursor/skills"},
		DevmapBin:    devmapPath,
	}); err != nil {
		t.Fatalf("seed domain skills: %v", err)
	}

	// Create an unrelated .agents/skills directory on disk.
	if err := os.MkdirAll(filepath.Join(root, ".agents", "skills"), 0o755); err != nil {
		t.Fatal(err)
	}

	// Make one recorded domain skill stale (matching receipt hash).
	staleRel := filepath.ToSlash(filepath.Join(".cursor/skills", loaded[0].Name, "SKILL.md"))
	stalePath := filepath.Join(root, filepath.FromSlash(staleRel))
	staleBytes := []byte("stale domain skill\n")
	if err := os.WriteFile(stalePath, staleBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	receiptPath := filepath.Join(root, ".devcouncil-skills.json")
	var receipt struct {
		Schema int               `json:"schema"`
		Files  map[string]string `json:"files"`
	}
	rawReceipt, err := os.ReadFile(receiptPath)
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(rawReceipt, &receipt); err != nil {
		t.Fatal(err)
	}
	receipt.Files[staleRel] = sha256HexBytes(staleBytes)
	updatedReceipt, _ := json.MarshalIndent(receipt, "", "  ")
	if err := os.WriteFile(receiptPath, updatedReceipt, 0o644); err != nil {
		t.Fatal(err)
	}

	report := refreshInstalledAssets(prefix, Options{
		LookPath:    noPath,
		RefreshRoot: root,
		RefreshHome: home,
	})
	if len(report.Errors) != 0 {
		t.Fatalf("unexpected refresh errors: %v", report.Errors)
	}
	got, err := os.ReadFile(stalePath)
	if err != nil || string(got) != string(loaded[0].Content) {
		t.Fatalf("domain skill under recorded .cursor/skills was not refreshed")
	}
	// Unrecorded .agents/skills and .claude/skills must remain untouched.
	for _, dest := range []string{".agents/skills", ".claude/skills"} {
		p := filepath.Join(root, filepath.FromSlash(dest), loaded[0].Name, "SKILL.md")
		if _, err := os.Stat(p); !os.IsNotExist(err) {
			t.Fatalf("unrecorded destination %s received domain skill: %s", dest, p)
		}
	}
}

func TestResolveRefreshHostBinPrecedenceAndIdentity(t *testing.T) {
	prefix := t.TempDir()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	pathHost := filepath.Join(t.TempDir(), hostBinaryName())
	pathLookup := func(name string) (string, error) {
		if name == hostBinaryName() {
			return pathHost, nil
		}
		return "", os.ErrNotExist
	}
	dcinstallExe := func() (string, error) {
		return filepath.Join(t.TempDir(), "dcinstall"), nil
	}

	// 1. Missing prefix host -> falls back to PATH host binary.
	if got := resolveRefreshHostBin(bindir, pathLookup, dcinstallExe); got != pathHost {
		t.Fatalf("resolveRefreshHostBin (PATH fallback) = %q, want %q", got, pathHost)
	}

	// 2. Missing prefix and PATH -> rejects dcinstall and arbitrary binaries,
	// accepts devcouncil/devc/dev (case-insensitive, with or without .exe).
	for _, tc := range []struct {
		exe  string
		want bool
	}{
		{"/tmp/devcouncil-bootstrap/dcinstall", false},
		{"/tmp/devcouncil-bootstrap/dcinstall.exe", false},
		{`C:\Users\me\AppData\Local\Temp\devcouncil-bootstrap\DCINSTALL.EXE`, false},
		{"/tmp/components.test", false},
		{"/usr/local/bin/devcouncil", true},
		{"/usr/local/bin/devc", true},
		{"/usr/local/bin/dev", true},
		{"/usr/local/bin/DevCouncil.EXE", true},
	} {
		got := resolveRefreshHostBin(bindir, noPath, func() (string, error) { return tc.exe, nil })
		if tc.want && got == "" {
			t.Errorf("resolveRefreshHostBin(exe=%q) = empty, want accepted", tc.exe)
		}
		if !tc.want && got != "" {
			t.Errorf("resolveRefreshHostBin(exe=%q) = %q, want empty", tc.exe, got)
		}
	}

	// 3. Present prefix host wins over PATH and os.Executable().
	prefixHost := filepath.Join(bindir, hostBinaryName())
	if err := os.WriteFile(prefixHost, []byte("host"), 0o755); err != nil {
		t.Fatal(err)
	}
	if got := resolveRefreshHostBin(bindir, pathLookup, dcinstallExe); got != prefixHost {
		t.Fatalf("resolveRefreshHostBin (prefix wins) = %q, want %q", got, prefixHost)
	}
}

func TestRefreshSkipsHostIntegrateWhenHostBinaryMissing(t *testing.T) {
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, ".devcouncil-integrate-claude.json"),
		[]byte(`{"schema":1,"host":"claude"}`), 0o644); err != nil {
		t.Fatal(err)
	}

	// A runnable devmap: since #392 refresh always asks it to refresh the
	// Claude plugins under RefreshHome, so a placeholder file would fail to
	// execute. CLAUDE_CONFIG_DIR is cleared so that call cannot reach a real
	// profile.
	t.Setenv("CLAUDE_CONFIG_DIR", "")
	prefix := t.TempDir()
	installRealDevmapInPrefix(t, prefix)

	report := refreshInstalledAssets(prefix, Options{
		Runner:      &fakeRunner{},
		LookPath:    noPath,
		RefreshRoot: root,
		RefreshHome: t.TempDir(),
	})
	if len(report.Errors) != 0 {
		t.Fatalf("unexpected refresh errors: %v", report.Errors)
	}
	if len(report.Refreshed) != 0 {
		t.Fatalf("unexpected refreshed assets: %v", report.Refreshed)
	}
	const wantNote = "skipped integrate:claude refresh (devcouncil host binary not found)"
	found := false
	for _, n := range report.Notes {
		if n == wantNote {
			found = true
			break
		}
	}
	if !found {
		t.Fatalf("report.Notes = %v, want %q", report.Notes, wantNote)
	}
}
