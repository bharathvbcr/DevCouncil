package components

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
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

// Req 3: Refresh discovery only targets assets with existing receipts/markers
// and scans sibling ~/.claude-* profiles for managed devmap-local plugins.
func TestRefreshDiscoveryIsStrictlyScopedToRecordedAssets(t *testing.T) {
	root := t.TempDir()
	home := t.TempDir()
	t.Setenv("CLAUDE_CONFIG_DIR", "")

	// Empty workspace & home -> nothing discovered.
	if hosts := recordedIntegrateHosts(root); len(hosts) != 0 {
		t.Fatalf("unexpected hosts in empty root: %v", hosts)
	}
	if dirs := discoverManagedClaudePluginDirs(home); len(dirs) != 0 {
		t.Fatalf("unexpected plugin dirs in empty home: %v", dirs)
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

	// Managed plugin registered in a sibling ~/.claude-work profile.
	marketplace := filepath.Join(home, "my-devmap-marketplace")
	pluginDir := filepath.Join(marketplace, "devmap", ".claude-plugin")
	if err := os.MkdirAll(pluginDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "plugin.json"), []byte(`{"name":"devmap"}`), 0o644); err != nil {
		t.Fatal(err)
	}
	knownDir := filepath.Join(home, ".claude-work", "plugins")
	if err := os.MkdirAll(knownDir, 0o755); err != nil {
		t.Fatal(err)
	}
	knownJSON := `{"devmap-local":{"source":{"source":"directory","path":"` + filepath.ToSlash(marketplace) + `"}}}`
	if err := os.WriteFile(filepath.Join(knownDir, "known_marketplaces.json"), []byte(knownJSON), 0o644); err != nil {
		t.Fatal(err)
	}

	dirs := discoverManagedClaudePluginDirs(home)
	if len(dirs) != 1 || filepath.Clean(dirs[0]) != filepath.Clean(marketplace) {
		t.Fatalf("discoverManagedClaudePluginDirs = %v, want [%s]", dirs, marketplace)
	}

	// Verify refreshInstalledAssets runs devmap claude plugin --out <marketplace>
	// when a devmap binary exists in prefix/bin.
	prefix := t.TempDir()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	devmapPath := filepath.Join(bindir, rustBinaryName("devmap"))
	if err := os.WriteFile(devmapPath, []byte("fake"), 0o755); err != nil {
		t.Fatal(err)
	}
	r := &fakeRunner{}
	report := refreshInstalledAssets(prefix, Options{
		Runner:      r,
		LookPath:    noPath,
		RefreshRoot: t.TempDir(), // empty root so only Claude plugin runs
		RefreshHome: home,
	})
	if len(report.Errors) != 0 {
		t.Fatalf("unexpected refresh errors: %v", report.Errors)
	}
	if len(r.calls) != 1 || !strings.Contains(r.calls[0], "claude plugin --out ") {
		t.Fatalf("expected claude plugin refresh call, got %v", r.calls)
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

	prefix := t.TempDir()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(bindir, rustBinaryName("devmap")), []byte("fake"), 0o755); err != nil {
		t.Fatal(err)
	}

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
