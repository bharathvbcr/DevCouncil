package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// integrateEnv is a repository and a HOME that belong to the test. Nothing here
// may reach the real ~/.codex, ~/.cursor or ~/.claude.json: the real devmap
// binary is driven, and it writes user-level host documents under $HOME.
func integrateEnv(t *testing.T) (home, repo string) {
	t.Helper()
	// Built before HOME moves: cargo and rustup find their toolchain there.
	// Stage a non-symlinked copy under the test's isolated $HOME/.local/bin/devmap
	// because `devmap integrate` rightly refuses `target/devcouncil-testbin/...`.
	builtBin := testsupport.Devmap(t)
	home = testsupport.IsolateHostConfig(t).Home
	repo = t.TempDir()
	installedDir := filepath.Join(home, ".local", "bin")
	if err := os.MkdirAll(installedDir, 0o755); err != nil {
		t.Fatalf("mkdir installed bin: %v", err)
	}
	// devmap.exe on Windows, or the staged copy is a file Windows will not run.
	devmapBin := filepath.Join(installedDir, testsupport.ExecutableName("devmap"))
	rawBin, err := os.ReadFile(builtBin)
	if err != nil {
		t.Fatalf("read built devmap: %v", err)
	}
	if err := os.WriteFile(devmapBin, rawBin, 0o755); err != nil {
		t.Fatalf("stage devmap: %v", err)
	}
	t.Setenv("DEVMAP_BIN", devmapBin)
	if out, err := exec.Command("git", "-C", repo, "init", "-q").CombinedOutput(); err != nil {
		t.Fatalf("git init: %v: %s", err, out)
	}
	return home, repo
}

// testDevmapCommand is the devmap path these tests have written into host
// entries. The devmap that runs is testsupport's copy under
// target/devcouncil-testbin, which devmap refuses to register. Never executed.
var testDevmapCommand = testsupport.AbsoluteFixturePath("/opt/devcouncil-test/bin/devmap")

func runDispatch(t *testing.T, args ...string) (code int, stdout, stderr string) {
	t.Helper()
	out, restoreOut := swapStdout(t)
	errw, restoreErr := swapStderr(t)
	code = dispatch(args)
	restoreErr()
	restoreOut()
	return code, out.String(), errw.String()
}

// `--check` is how a script asks "is this installed?". It exited 0 for every
// host on a tree with nothing installed, because the report printed and the
// command returned success regardless of what the report said.
func TestIntegrateCheckExitsOneOnDrift(t *testing.T) {
	_, repo := integrateEnv(t)
	code, stdout, stderr := runDispatch(t, "integrate", "claude", "--check", "--project-root", repo,
		"--devmap-command", testDevmapCommand)
	if code != 1 {
		t.Fatalf("exit %d, want 1 (drift)\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if !strings.Contains(stdout, `"drift"`) && !strings.Contains(stdout, `"missing"`) {
		t.Fatalf("the receipt must still be printed:\n%s", stdout)
	}
}

func TestIntegrateCheckExitsZeroOnceInstalled(t *testing.T) {
	_, repo := integrateEnv(t)
	if code, stdout, stderr := runDispatch(t, "integrate", "claude", "--apply", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("apply: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	code, stdout, stderr := runDispatch(t, "integrate", "claude", "--check", "--project-root", repo,
		"--devmap-command", testDevmapCommand)
	if code != 0 {
		t.Fatalf("check after apply: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
}

// A document devmap refuses is not "drift": devmap's error envelope was decoded
// as a report with check_ok false, so the refused file vanished from the receipt
// and the command exited 0. It is its own exit code, and it names the file.
func TestIntegrateCheckDistinguishesARefusalFromDrift(t *testing.T) {
	home, repo := integrateEnv(t)
	cursorDir := filepath.Join(home, ".cursor")
	if err := os.MkdirAll(cursorDir, 0o755); err != nil {
		t.Fatal(err)
	}
	jsonc := filepath.Join(cursorDir, "mcp.json")
	if err := os.WriteFile(jsonc, []byte("// my servers\n{\"mcpServers\":{}}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	code, stdout, stderr := runDispatch(t, "integrate", "cursor", "--check", "--project-root", repo,
		"--devmap-command", testDevmapCommand)
	if code != exitDevmapRefused {
		t.Fatalf("exit %d, want %d (devmap refused)\nstdout=%s\nstderr=%s", code, exitDevmapRefused, stdout, stderr)
	}
	if !strings.Contains(stderr, "mcp.json") {
		t.Fatalf("the refusal must name the failing path:\n%s", stderr)
	}
	if strings.Contains(stdout, `"drift"`) {
		t.Fatalf("a refusal must not be presented as drift:\n%s", stdout)
	}
}

func TestIntegrateHelpExitsZeroAndConflictingModesAreRefused(t *testing.T) {
	integrateEnv(t)
	code, _, stderr := runDispatch(t, "integrate", "--help")
	if code != 0 || !strings.Contains(stderr, "devcouncil integrate HOST") {
		t.Fatalf("integrate --help: exit %d, stderr=%q", code, stderr)
	}
	code, _, stderr = runDispatch(t, "integrate", "claude", "--help")
	if code != 0 {
		t.Fatalf("integrate HOST --help: exit %d, stderr=%q", code, stderr)
	}
	for _, flags := range [][]string{{"--apply", "--check"}, {"--check", "--apply"}, {"--dry-run", "--apply"}} {
		code, _, stderr = runDispatch(t, append([]string{"integrate", "claude"}, flags...)...)
		if code != 2 || !strings.Contains(stderr, "conflicting") {
			t.Fatalf("%v: exit %d, stderr=%q; want 2 and a conflict message", flags, code, stderr)
		}
	}
	// Repeating one mode is not a conflict.
	if code, _, stderr = runDispatch(t, "integrate", "claude", "--check", "--check", "--project-root", t.TempDir()); code == 2 {
		t.Fatalf("a repeated mode flag was refused: %s", stderr)
	}
}

// The way back: --remove follows the apply's receipt, defaults to a check, and
// leaves the user's own configuration alone.
func TestIntegrateRemoveUndoesAnApplyThroughTheCLI(t *testing.T) {
	home, repo := integrateEnv(t)
	userConfig := "# my codex config\nmodel = \"o5\"   # trailing comment\n"
	codexConfig := filepath.Join(home, ".codex", "config.toml")
	if err := os.MkdirAll(filepath.Dir(codexConfig), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(codexConfig, []byte(userConfig), 0o644); err != nil {
		t.Fatal(err)
	}
	if code, stdout, stderr := runDispatch(t, "integrate", "codex", "--apply", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("apply: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	registered, _ := os.ReadFile(codexConfig)
	if !strings.Contains(string(registered), "[mcp_servers.devmap]") || !strings.HasPrefix(string(registered), userConfig) {
		t.Fatalf("apply did not register beside the user's lines:\n%s", registered)
	}

	// Default is a check: nothing is removed and the exit says it is still there.
	if code, stdout, stderr := runDispatch(t, "integrate", "codex", "--remove", "--project-root", repo); code != 1 {
		t.Fatalf("bare --remove: exit %d, want 1 (still registered)\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if got, _ := os.ReadFile(codexConfig); string(got) != string(registered) {
		t.Fatal("a check removed something")
	}

	if code, stdout, stderr := runDispatch(t, "integrate", "codex", "--remove", "--apply", "--project-root", repo); code != 0 {
		t.Fatalf("remove: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if got, _ := os.ReadFile(codexConfig); string(got) != userConfig {
		t.Fatalf("the user's config did not come back byte for byte:\n%s", got)
	}
	// The receipt is spent: a second remove has nothing to follow.
	if code, _, stderr := runDispatch(t, "integrate", "codex", "--remove", "--apply", "--project-root", repo); code != 1 || !strings.Contains(stderr, "no apply receipt") {
		t.Fatalf("second remove: exit %d, stderr=%q", code, stderr)
	}
}

// --devmap-command is refused at the command line when it names nothing, and
// with --remove, which writes no entry for it to name, and when relative. Each
// is a usage error (2), never drift (1). None of these reaches devmap.
func TestIntegrateDevmapCommandFlagIsValidated(t *testing.T) {
	_, repo := integrateEnv(t)
	for _, tc := range []struct {
		args []string
		code int
		want string
	}{
		{[]string{"--devmap-command"}, 2, "--devmap-command needs a path"},
		{[]string{"--devmap-command", " "}, 2, "--devmap-command needs a path"},
		{[]string{"--remove", "--devmap-command", testDevmapCommand}, 2, "--remove writes no entry"},
		{[]string{"--apply", "--devmap-command", "bin/devmap"}, 2, "must be an absolute path"},
	} {
		args := append([]string{"integrate", "claude", "--project-root", repo}, tc.args...)
		code, stdout, stderr := runDispatch(t, args...)
		if code != tc.code || !strings.Contains(stderr, tc.want) {
			t.Errorf("%v: exit %d, want %d and %q\nstdout=%s\nstderr=%s", tc.args, code, tc.code, tc.want, stdout, stderr)
		}
	}
	if entries, _ := os.ReadDir(repo); len(entries) != 1 {
		t.Fatalf("a refused flag wrote into the repository: %v", entries)
	}
}

func TestDoctorReportsCodexIntegrationDriftParseErrorAndRefusal(t *testing.T) {
	_, repo := integrateEnv(t)
	if code, stdout, stderr := runDispatch(t, "integrate", "codex", "--apply", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("apply codex: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}

	codexConfig := filepath.Join(repo, ".codex", "config.toml")
	installed, err := os.ReadFile(codexConfig)
	if err != nil {
		t.Fatalf("read %s: %v", codexConfig, err)
	}

	// Clean Codex registration produces no codex integration problems.
	_, stdout, stderr := runDispatch(t, "doctor", "--json", "--project-root", repo)
	if strings.Contains(stdout, "codex integration:") {
		t.Fatalf("healthy codex integration reported a problem:\nstdout=%s\nstderr=%s", stdout, stderr)
	}

	// 1. Drifted `[mcp_servers.devcouncil]` (wrong command) is reported without modifying the file.
	drifted := strings.Replace(string(installed), "args = [\"mcp\"]", "args = [\"stale\"]", 1)
	if drifted == string(installed) {
		t.Fatalf("could not construct drifted config from:\n%s", installed)
	}
	if err := os.WriteFile(codexConfig, []byte(drifted), 0o644); err != nil {
		t.Fatal(err)
	}
	code, stdout, stderr := runDispatch(t, "doctor", "--json", "--project-root", repo)
	if code != 1 {
		t.Fatalf("doctor on drifted codex config: exit %d, want 1\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if !strings.Contains(stdout, "codex integration:") || !strings.Contains(stdout, "drifted") {
		t.Fatalf("doctor did not report codex drift:\nstdout=%s\nstderr=%s", stdout, stderr)
	}
	if got, _ := os.ReadFile(codexConfig); string(got) != drifted {
		t.Fatalf("doctor modified drifted %s", codexConfig)
	}

	// 2. Broken TOML (parse error) is reported without modifying the file.
	broken := "this is = = not toml\n"
	if err := os.WriteFile(codexConfig, []byte(broken), 0o644); err != nil {
		t.Fatal(err)
	}
	code, stdout, stderr = runDispatch(t, "doctor", "--json", "--project-root", repo)
	if code != 1 {
		t.Fatalf("doctor on broken codex config: exit %d, want 1\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if !strings.Contains(stdout, "codex integration:") || !strings.Contains(stdout, "not TOML") {
		t.Fatalf("doctor did not report codex TOML parse error:\nstdout=%s\nstderr=%s", stdout, stderr)
	}
	if got, _ := os.ReadFile(codexConfig); string(got) != broken {
		t.Fatalf("doctor modified broken %s", codexConfig)
	}

	// 3. Uneditable inline table layout refusal is reported without modifying the file.
	inlineRefusal := "mcp_servers = { devcouncil = { command = \"/old/devcouncil\", args = [\"mcp\"] } }\n"
	if err := os.WriteFile(codexConfig, []byte(inlineRefusal), 0o644); err != nil {
		t.Fatal(err)
	}
	code, stdout, stderr = runDispatch(t, "doctor", "--json", "--project-root", repo)
	if code != 1 {
		t.Fatalf("doctor on inline-table codex config: exit %d, want 1\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if !strings.Contains(stdout, "codex integration:") || !strings.Contains(stdout, "edit it by hand") {
		t.Fatalf("doctor did not report codex layout refusal:\nstdout=%s\nstderr=%s", stdout, stderr)
	}
	if got, _ := os.ReadFile(codexConfig); string(got) != inlineRefusal {
		t.Fatalf("doctor modified refused %s", codexConfig)
	}
}

func TestDoctorIgnoresUnintegratedCodexConfig(t *testing.T) {
	_, repo := integrateEnv(t)
	codexConfig := filepath.Join(repo, ".codex", "config.toml")
	if err := os.MkdirAll(filepath.Dir(codexConfig), 0o755); err != nil {
		t.Fatal(err)
	}

	cases := []struct {
		name    string
		content string
	}{
		{
			name:    "inline_table_mcp_servers",
			content: "mcp_servers = { other = { command = \"foo\" } }\n",
		},
		{
			name:    "non_table_mcp_servers",
			content: "mcp_servers = \"not-a-table\"\n",
		},
		{
			name:    "broken_toml",
			content: "this is = = not toml\n",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if err := os.WriteFile(codexConfig, []byte(tc.content), 0o644); err != nil {
				t.Fatal(err)
			}
			_, stdout, stderr := runDispatch(t, "doctor", "--json", "--project-root", repo)
			if strings.Contains(stdout, "codex integration:") {
				t.Fatalf("doctor reported codex integration problem for unintegrated %s:\nstdout=%s\nstderr=%s", tc.name, stdout, stderr)
			}
			if got, _ := os.ReadFile(codexConfig); string(got) != tc.content {
				t.Fatalf("doctor modified unintegrated %s", codexConfig)
			}
		})
	}
}

func TestIntegrateClaudeStrictDriftRetireDuplicatesAndDoctor(t *testing.T) {
	home, repo := integrateEnv(t)

	// 1. Pre-plugin apply installs `.mcp.json` (`--root <repo>`) and 5 `.claude/skills/` files.
	if code, stdout, stderr := runDispatch(t, "integrate", "claude", "--apply", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("pre-plugin apply: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}

	// 2. Enable the DevMap Claude plugin with its 5 skills under the isolated $HOME.
	pluginDir := filepath.Join(home, ".claude", "plugins", "cache", "devmap-local", "devmap", "0.2.5")
	if err := os.MkdirAll(pluginDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, ".mcp.json"),
		[]byte(`{"mcpServers":{"devmap":{"type":"stdio","command":"devmap","args":["mcp"]}}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	for _, skill := range []string{"devmap", "devmap-exploring", "devmap-debugging", "devmap-impact", "devmap-refactoring"} {
		dir := filepath.Join(pluginDir, "skills", skill)
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "SKILL.md"), []byte("# "+skill+"\n"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.MkdirAll(filepath.Join(home, ".claude", "plugins"), 0o755); err != nil {
		t.Fatal(err)
	}
	installedJSON := `{"version":2,"plugins":{"devmap@devmap-local":[{"scope":"user","installPath":"` + filepath.ToSlash(pluginDir) + `","version":"0.2.5"}]}}`
	if err := os.WriteFile(filepath.Join(home, ".claude", "plugins", "installed_plugins.json"), []byte(installedJSON), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, ".claude", "settings.json"),
		[]byte(`{"enabledPlugins":{"devmap@devmap-local":true}}`), 0o644); err != nil {
		t.Fatal(err)
	}

	// 3. `devcouncil integrate claude --check` exits 1 and marks `.mcp.json` and `.claude/skills/` as needs_attention.
	code, stdout, stderr := runDispatch(t, "integrate", "claude", "--check", "--project-root", repo,
		"--devmap-command", testDevmapCommand)
	if code != 1 {
		t.Fatalf("check beside plugin: exit %d, want 1\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	if !strings.Contains(stdout, `"needs_attention"`) || !strings.Contains(stdout, `.mcp.json`) || !strings.Contains(stdout, `.claude/skills/devmap/SKILL.md`) {
		t.Fatalf("check output must mark .mcp.json and .claude/skills as needs_attention:\n%s", stdout)
	}

	// 4. `devcouncil doctor --json` surfaces both duplicate MCP and duplicate skills warnings.
	docCode, docOut, docErr := runDispatch(t, "doctor", "--json", "--project-root", repo)
	if docCode != 1 {
		t.Fatalf("doctor before retirement: exit %d, want 1\nstdout=%s\nstderr=%s", docCode, docOut, docErr)
	}
	if !strings.Contains(docOut, "duplicate mcp:") || !strings.Contains(docOut, "duplicate skills:") || !strings.Contains(docOut, "--retire-duplicates") {
		t.Fatalf("doctor before retirement must report duplicate mcp and duplicate skills with --retire-duplicates:\n%s", docOut)
	}

	// 5. `--remove --retire-duplicates` is rejected with exit 2.
	if badCode, _, badErr := runDispatch(t, "integrate", "claude", "--remove", "--retire-duplicates", "--project-root", repo); badCode != 2 {
		t.Fatalf("--remove --retire-duplicates: exit %d, want 2 (stderr=%s)", badCode, badErr)
	}

	// 6. `devcouncil integrate claude --apply --retire-duplicates` retires self-owned duplicates.
	if code, stdout, stderr = runDispatch(t, "integrate", "claude", "--apply", "--retire-duplicates", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("apply --retire-duplicates: exit %d\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}

	// 7. After retirement, `--check` exits 0 and `devcouncil doctor --json` has neither duplicate warning.
	if code, stdout, stderr = runDispatch(t, "integrate", "claude", "--check", "--project-root", repo,
		"--devmap-command", testDevmapCommand); code != 0 {
		t.Fatalf("check after retirement: exit %d, want 0\nstdout=%s\nstderr=%s", code, stdout, stderr)
	}
	_, docAfterOut, _ := runDispatch(t, "doctor", "--json", "--project-root", repo)
	if strings.Contains(docAfterOut, "duplicate mcp:") || strings.Contains(docAfterOut, "duplicate skills:") {
		t.Fatalf("doctor after retirement must not report duplicate mcp or duplicate skills:\n%s", docAfterOut)
	}
}
