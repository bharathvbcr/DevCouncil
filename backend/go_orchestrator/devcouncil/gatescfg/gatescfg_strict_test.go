package gatescfg

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
)

func TestLoadRejectsUnknownNestedAndEmptyGateConfig(t *testing.T) {
	cases := []struct {
		name     string
		body     string
		wantSub  string
		wantLine string
	}{
		{
			name:     "typo key gates.mod",
			body:     "gates:\n  mod: enforce\n",
			wantSub:  "gates.mod",
			wantLine: "2",
		},
		{
			name:     "empty gates.mode",
			body:     "gates:\n  mode:\n",
			wantSub:  "gates.mode",
			wantLine: "2",
		},
		{
			name:     "empty map gates.mode {}",
			body:     "gates:\n  mode: {}\n",
			wantSub:  "gates.mode",
			wantLine: "2",
		},
		{
			name:     "empty list gates.mode []",
			body:     "gates:\n  mode: []\n",
			wantSub:  "gates.mode",
			wantLine: "2",
		},
		{
			name:     "null gates.mode",
			body:     "gates:\n  mode: null\n",
			wantSub:  "gates.mode",
			wantLine: "2",
		},
		{
			name:     "tilde gates.mode",
			body:     "gates:\n  mode: ~\n",
			wantSub:  "gates.mode",
			wantLine: "2",
		},
		{
			name:     "nested gates.mode.nested",
			body:     "gates:\n  mode:\n    nested: enforce\n",
			wantSub:  "gates.mode.nested",
			wantLine: "3",
		},
		{
			name:     "empty gates section",
			body:     "gates:\n",
			wantSub:  "gates",
			wantLine: "1",
		},
		{
			name:     "unknown block list under gates",
			body:     "gates:\n  extra:\n    - enforce\n",
			wantSub:  "gates.extra",
			wantLine: "3",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			writeCfg(t, root, tc.body)
			snap := Load(root)
			if snap.VerificationMode != ModeEnforce {
				t.Errorf("VerificationMode = %q, want %q (snap=%+v)", snap.VerificationMode, ModeEnforce, snap)
			}
			if snap.VerificationOrigin != OriginInvalid {
				t.Errorf("VerificationOrigin = %q, want %q (snap=%+v)", snap.VerificationOrigin, OriginInvalid, snap)
			}
			if snap.Error == "" {
				t.Fatalf("expected non-empty Error for %s", tc.name)
			}
			if !strings.Contains(snap.Error, tc.wantSub) {
				t.Errorf("Error %q does not mention %q", snap.Error, tc.wantSub)
			}
			if !strings.Contains(snap.Error, tc.wantLine) {
				t.Errorf("Error %q does not mention line %s", snap.Error, tc.wantLine)
			}
		})
	}
}

func TestLoadAllowsForeignNamespacesWithoutGates(t *testing.T) {
	root := t.TempDir()
	writeCfg(t, root, "project:\n  name: demo\nindexing:\n  primary_languages:\n    - go\nmodels:\n  provider: openrouter\nintegrations:\n  warp:\n    enabled: true\n")
	snap := Load(root)
	if snap.VerificationMode != ModeOff || snap.VerificationOrigin != OriginDefault || snap.Error != "" {
		t.Fatalf("foreign namespaces without gates = %+v, want off/default with no error", snap)
	}
}

func TestResolveWorkbenchDBRejectsUnknownAndMalformedKeys(t *testing.T) {
	cases := []struct {
		name    string
		body    string
		wantSub string
	}{
		{
			name:    "unknown workbench key",
			body:    "workbench:\n  path: .devcouncil/state.sqlite\n",
			wantSub: "workbench.path",
		},
		{
			name:    "nested workbench.db key",
			body:    "workbench:\n  db:\n    path: .devcouncil/state.sqlite\n",
			wantSub: "workbench.db.path",
		},
		{
			name:    "block list workbench.db",
			body:    "workbench:\n  db:\n    - .devcouncil/state.sqlite\n",
			wantSub: "block list",
		},
		{
			name:    "empty workbench.db",
			body:    "workbench:\n  db:\n",
			wantSub: "workbench.db",
		},
		{
			name:    "scalar workbench",
			body:    "workbench: .devcouncil/state.sqlite\n",
			wantSub: "workbench",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			writeCfg(t, root, tc.body)
			_, err := ResolveWorkbenchDB(root)
			if err == nil {
				t.Fatalf("expected error for %s, got nil", tc.name)
			}
			if !strings.Contains(err.Error(), tc.wantSub) {
				t.Errorf("error %q does not contain %q", err.Error(), tc.wantSub)
			}
		})
	}
}

func TestResolveWorkbenchDBAcceptsValidAndMissingConfig(t *testing.T) {
	root := t.TempDir()
	loc, err := ResolveWorkbenchDB(root)
	if err != nil {
		t.Fatalf("missing config errored: %v", err)
	}
	if loc.Origin != OriginDefault {
		t.Errorf("Origin = %q, want %q", loc.Origin, OriginDefault)
	}

	writeCfg(t, root, "workbench:\n  db: .devcouncil/custom.sqlite\nproject:\n  name: demo\n")
	loc, err = ResolveWorkbenchDB(root)
	if err != nil {
		t.Fatalf("valid workbench.db errored: %v", err)
	}
	want := filepath.Join(root, ".devcouncil", "custom.sqlite")
	if loc.Path != want || loc.Origin != OriginConfig {
		t.Errorf("got (%q, %q), want (%q, %q)", loc.Path, loc.Origin, want, OriginConfig)
	}
	_ = os.RemoveAll(root)
}

func TestResolveWorkbenchDBSymlinkContainment(t *testing.T) {
	t.Run("symlinked ancestor with missing child subdir outside repo", func(t *testing.T) {
		root := t.TempDir()
		outside := t.TempDir()
		dir := filepath.Join(root, ".devcouncil")
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(outside, filepath.Join(dir, "out")); err != nil {
			t.Fatal(err)
		}
		writeCfg(t, root, "workbench:\n  db: .devcouncil/out/sub/state.sqlite\n")
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for symlinked ancestor with missing child subdir, got nil")
		}
	})

	t.Run("symlinked ancestor pointing inside .devcouncil", func(t *testing.T) {
		root := t.TempDir()
		dir := filepath.Join(root, ".devcouncil")
		realSub := filepath.Join(dir, "real", "sub")
		if err := os.MkdirAll(realSub, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(filepath.Join(dir, "real"), filepath.Join(dir, "alias")); err != nil {
			t.Fatal(err)
		}
		writeCfg(t, root, "workbench:\n  db: .devcouncil/alias/sub/state.sqlite\n")
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for internal symlinked ancestor, got nil")
		}
	})

	t.Run("dangling symlink ancestor", func(t *testing.T) {
		root := t.TempDir()
		dir := filepath.Join(root, ".devcouncil")
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		missingTarget := filepath.Join(t.TempDir(), "does-not-exist")
		if err := os.Symlink(missingTarget, filepath.Join(dir, "dangling")); err != nil {
			t.Fatal(err)
		}
		writeCfg(t, root, "workbench:\n  db: .devcouncil/dangling/sub/state.sqlite\n")
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for dangling symlink ancestor, got nil")
		}
	})

	t.Run("symlinked .devcouncil directory", func(t *testing.T) {
		root := t.TempDir()
		outside := t.TempDir()
		if err := os.Symlink(outside, filepath.Join(root, ".devcouncil")); err != nil {
			t.Fatal(err)
		}
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for symlinked .devcouncil directory without config, got nil")
		}
		if err := os.WriteFile(filepath.Join(outside, "config.yaml"), []byte("workbench:\n  db: .devcouncil/state.sqlite\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for symlinked .devcouncil directory with config, got nil")
		}
	})

	t.Run("dangling symlinked .devcouncil directory", func(t *testing.T) {
		root := t.TempDir()
		missingTarget := filepath.Join(t.TempDir(), "missing-devcouncil")
		if err := os.Symlink(missingTarget, filepath.Join(root, ".devcouncil")); err != nil {
			t.Fatal(err)
		}
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for dangling symlinked .devcouncil directory, got nil")
		}
	})

	t.Run("symlinked config.yaml", func(t *testing.T) {
		root := t.TempDir()
		outside := t.TempDir()
		dir := filepath.Join(root, ".devcouncil")
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		target := filepath.Join(outside, "real.yaml")
		if err := os.WriteFile(target, []byte("workbench:\n  db: .devcouncil/custom.sqlite\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(target, filepath.Join(dir, "config.yaml")); err != nil {
			t.Fatal(err)
		}
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for symlinked config.yaml, got nil")
		}
	})

	t.Run("dangling symlinked config.yaml", func(t *testing.T) {
		root := t.TempDir()
		dir := filepath.Join(root, ".devcouncil")
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(filepath.Join(dir, "missing.yaml"), filepath.Join(dir, "config.yaml")); err != nil {
			t.Fatal(err)
		}
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for dangling symlinked config.yaml, got nil")
		}
	})

	t.Run("valid nested missing subdirectory inside .devcouncil", func(t *testing.T) {
		root := t.TempDir()
		writeCfg(t, root, "workbench:\n  db: .devcouncil/nested/deeper/state.sqlite\n")
		loc, err := ResolveWorkbenchDB(root)
		if err != nil {
			t.Fatalf("valid nested missing subdir errored: %v", err)
		}
		want := filepath.Join(root, ".devcouncil", "nested", "deeper", "state.sqlite")
		if loc.Path != want || loc.Origin != OriginConfig {
			t.Errorf("got (%q, %q), want (%q, %q)", loc.Path, loc.Origin, want, OriginConfig)
		}
	})

	t.Run("symlinked repo root with valid nested missing subdir", func(t *testing.T) {
		realRoot := t.TempDir()
		writeCfg(t, realRoot, "workbench:\n  db: .devcouncil/nested/deeper/state.sqlite\n")
		linkParent := t.TempDir()
		linkRoot := filepath.Join(linkParent, "repo-link")
		if err := os.Symlink(realRoot, linkRoot); err != nil {
			t.Fatal(err)
		}
		loc, err := ResolveWorkbenchDB(linkRoot)
		if err != nil {
			t.Fatalf("symlinked repo root errored: %v", err)
		}
		want := filepath.Join(linkRoot, ".devcouncil", "nested", "deeper", "state.sqlite")
		if loc.Path != want || loc.Origin != OriginConfig {
			t.Errorf("got (%q, %q), want (%q, %q)", loc.Path, loc.Origin, want, OriginConfig)
		}
	})

	t.Run("symlink loop ancestor fails closed", func(t *testing.T) {
		root := t.TempDir()
		dir := filepath.Join(root, ".devcouncil")
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		loop := filepath.Join(dir, "loop")
		if err := os.Symlink(loop, loop); err != nil {
			t.Fatal(err)
		}
		writeCfg(t, root, "workbench:\n  db: .devcouncil/loop/sub/state.sqlite\n")
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for symlink loop ancestor, got nil")
		}
	})

	t.Run("unsearchable ancestor directory fails closed", func(t *testing.T) {
		if os.Geteuid() == 0 {
			t.Skip("root bypasses chmod 0000")
		}
		if runtime.GOOS == "windows" {
			t.Skip("Windows chmod 0000 does not deny owner traversal")
		}
		root := t.TempDir()
		locked := filepath.Join(root, ".devcouncil", "locked")
		if err := os.MkdirAll(locked, 0o755); err != nil {
			t.Fatal(err)
		}
		writeCfg(t, root, "workbench:\n  db: .devcouncil/locked/sub/state.sqlite\n")
		if err := os.Chmod(locked, 0); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = os.Chmod(locked, 0o755) })
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected error for unsearchable ancestor directory, got nil")
		}
	})
}

func TestResolveWorkbenchDBStateDirEnvOverride(t *testing.T) {
	t.Run("isolates per-repo database deterministically under DEVCOUNCIL_STATE_DIR", func(t *testing.T) {
		stateDir := t.TempDir()
		repoA := t.TempDir()
		repoB := t.TempDir()
		t.Setenv(WorkbenchStateDirEnv, stateDir)

		locA1, err := ResolveWorkbenchDB(repoA)
		if err != nil {
			t.Fatalf("ResolveWorkbenchDB(repoA) errored: %v", err)
		}
		locA2, err := ResolveWorkbenchDB(repoA)
		if err != nil {
			t.Fatalf("second ResolveWorkbenchDB(repoA) errored: %v", err)
		}
		locB, err := ResolveWorkbenchDB(repoB)
		if err != nil {
			t.Fatalf("ResolveWorkbenchDB(repoB) errored: %v", err)
		}
		if locA1.Origin != OriginEnv || locB.Origin != OriginEnv {
			t.Fatalf("origins = (%q, %q), want %q", locA1.Origin, locB.Origin, OriginEnv)
		}
		if locA1.Path != locA2.Path {
			t.Fatalf("non-deterministic path for repoA: %q vs %q", locA1.Path, locA2.Path)
		}
		if locA1.Path == locB.Path {
			t.Fatalf("distinct repos collided on %q", locA1.Path)
		}
		if filepath.Base(locA1.Path) != "state.sqlite" {
			t.Fatalf("expected state.sqlite basename, got %q", locA1.Path)
		}
		if err := lexicallyInside(stateDir, locA1.Path); err != nil {
			t.Fatalf("expected path inside %q, got %q: %v", stateDir, locA1.Path, err)
		}
	})

	t.Run("rejects relative DEVCOUNCIL_STATE_DIR", func(t *testing.T) {
		root := t.TempDir()
		t.Setenv(WorkbenchStateDirEnv, "relative/state-dir")
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected relative DEVCOUNCIL_STATE_DIR to be rejected")
		}
	})

	t.Run("rejects symlinked DEVCOUNCIL_STATE_DIR", func(t *testing.T) {
		root := t.TempDir()
		realDir := t.TempDir()
		linkDir := filepath.Join(t.TempDir(), "state-link")
		if err := os.Symlink(realDir, linkDir); err != nil {
			t.Fatal(err)
		}
		t.Setenv(WorkbenchStateDirEnv, linkDir)
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected symlinked DEVCOUNCIL_STATE_DIR to be rejected")
		}
	})

	t.Run("rejects nonexistent child under symlinked DEVCOUNCIL_STATE_DIR", func(t *testing.T) {
		root := t.TempDir()
		realDir := t.TempDir()
		linkDir := filepath.Join(t.TempDir(), "state-link")
		if err := os.Symlink(realDir, linkDir); err != nil {
			t.Fatal(err)
		}
		t.Setenv(WorkbenchStateDirEnv, filepath.Join(linkDir, "nonexistent-sub"))
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected nonexistent child under symlinked DEVCOUNCIL_STATE_DIR to be rejected")
		}
	})

	t.Run("rejects nested nonexistent child under symlinked DEVCOUNCIL_STATE_DIR", func(t *testing.T) {
		root := t.TempDir()
		realDir := t.TempDir()
		linkDir := filepath.Join(t.TempDir(), "state-link")
		if err := os.Symlink(realDir, linkDir); err != nil {
			t.Fatal(err)
		}
		t.Setenv(WorkbenchStateDirEnv, filepath.Join(linkDir, "a", "b"))
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected nested nonexistent child under symlinked DEVCOUNCIL_STATE_DIR to be rejected")
		}
	})

	t.Run("rejects nonexistent child under existing dir inside symlinked ancestor", func(t *testing.T) {
		root := t.TempDir()
		realDir := t.TempDir()
		existingSub := filepath.Join(realDir, "existing")
		if err := os.Mkdir(existingSub, 0o755); err != nil {
			t.Fatal(err)
		}
		linkDir := filepath.Join(t.TempDir(), "state-link")
		if err := os.Symlink(realDir, linkDir); err != nil {
			t.Fatal(err)
		}
		t.Setenv(WorkbenchStateDirEnv, filepath.Join(linkDir, "existing", "nonexistent-sub"))
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected nonexistent child under existing dir inside symlinked ancestor to be rejected")
		}
	})

	t.Run("rejects existing dir inside symlinked ancestor", func(t *testing.T) {
		root := t.TempDir()
		realDir := t.TempDir()
		existingSub := filepath.Join(realDir, "existing")
		if err := os.Mkdir(existingSub, 0o755); err != nil {
			t.Fatal(err)
		}
		linkDir := filepath.Join(t.TempDir(), "state-link")
		if err := os.Symlink(realDir, linkDir); err != nil {
			t.Fatal(err)
		}
		t.Setenv(WorkbenchStateDirEnv, filepath.Join(linkDir, "existing"))
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected existing dir inside symlinked ancestor to be rejected")
		}
	})

	t.Run("rejects DEVCOUNCIL_STATE_DIR under regular file ancestor", func(t *testing.T) {
		root := t.TempDir()
		filePath := filepath.Join(t.TempDir(), "not-a-dir")
		if err := os.WriteFile(filePath, []byte("x"), 0o600); err != nil {
			t.Fatal(err)
		}
		t.Setenv(WorkbenchStateDirEnv, filepath.Join(filePath, "nonexistent-sub"))
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected DEVCOUNCIL_STATE_DIR under regular file ancestor to be rejected")
		}
	})

	t.Run("accepts nonexistent child under real DEVCOUNCIL_STATE_DIR", func(t *testing.T) {
		root := t.TempDir()
		realDir := t.TempDir()
		stateDir := filepath.Join(realDir, "nonexistent-sub")
		t.Setenv(WorkbenchStateDirEnv, stateDir)
		loc, err := ResolveWorkbenchDB(root)
		if err != nil {
			t.Fatalf("expected nonexistent child under real dir to succeed, got: %v", err)
		}
		if loc.Origin != OriginEnv {
			t.Fatalf("origin = %q, want %q", loc.Origin, OriginEnv)
		}
		if err := lexicallyInside(stateDir, loc.Path); err != nil {
			t.Fatalf("expected path inside %q, got %q: %v", stateDir, loc.Path, err)
		}
	})

	t.Run("rejects DEVCOUNCIL_STATE_DIR exceeding ancestor walk depth limit", func(t *testing.T) {
		root := t.TempDir()
		parts := make([]string, 0, 260)
		parts = append(parts, t.TempDir())
		for i := 0; i < 258; i++ {
			parts = append(parts, "d")
		}
		t.Setenv(WorkbenchStateDirEnv, filepath.Join(parts...))
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected overly deep nonexistent DEVCOUNCIL_STATE_DIR to be rejected")
		}
	})

	t.Run("rejects symlinked per-repo parent directory inside DEVCOUNCIL_STATE_DIR", func(t *testing.T) {
		root := t.TempDir()
		stateDir := t.TempDir()
		outside := t.TempDir()
		t.Setenv(WorkbenchStateDirEnv, stateDir)

		loc, err := ResolveWorkbenchDB(root)
		if err != nil {
			t.Fatalf("initial resolve failed: %v", err)
		}
		repoSubDir := filepath.Dir(loc.Path)
		if err := os.Symlink(outside, repoSubDir); err != nil {
			t.Fatal(err)
		}
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected symlinked per-repo parent dir to be rejected")
		}
	})

	t.Run("rejects symlinked target database file inside DEVCOUNCIL_STATE_DIR", func(t *testing.T) {
		root := t.TempDir()
		stateDir := t.TempDir()
		outsideFile := filepath.Join(t.TempDir(), "evil.sqlite")
		if err := os.WriteFile(outsideFile, []byte("x"), 0o600); err != nil {
			t.Fatal(err)
		}
		t.Setenv(WorkbenchStateDirEnv, stateDir)

		loc, err := ResolveWorkbenchDB(root)
		if err != nil {
			t.Fatalf("initial resolve failed: %v", err)
		}
		if err := os.MkdirAll(filepath.Dir(loc.Path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(outsideFile, loc.Path); err != nil {
			t.Fatal(err)
		}
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected symlinked state.sqlite to be rejected")
		}
	})

	t.Run("hostile config.yaml still rejected when DEVCOUNCIL_STATE_DIR is unset", func(t *testing.T) {
		root := t.TempDir()
		t.Setenv(WorkbenchStateDirEnv, "")
		writeCfg(t, root, "workbench:\n  db: ../escape.sqlite\n")
		if _, err := ResolveWorkbenchDB(root); err == nil {
			t.Fatal("expected hostile config.yaml outside .devcouncil/ to be rejected")
		}
	})
}

func TestLoadRejectsInvalidVerificationExecutionAndVerifySections(t *testing.T) {
	cases := []struct {
		name    string
		body    string
		wantSub string
	}{
		{
			name:    "unknown verification key with gates.mode omitted",
			body:    "verification:\n  diff_coverage:\n    enforse: true\n",
			wantSub: "verification.diff_coverage.enforse",
		},
		{
			name:    "unknown verification key with gates.mode off",
			body:    "gates:\n  mode: off\nverification:\n  diff_coverage:\n    enforse: true\n",
			wantSub: "verification.diff_coverage.enforse",
		},
		{
			name:    "out-of-range min_ratio with gates.mode off",
			body:    "gates:\n  mode: off\nverification:\n  diff_coverage:\n    min_ratio: 1.5\n",
			wantSub: "min_ratio",
		},
		{
			name:    "invalid rigor mode with gates.mode off",
			body:    "gates:\n  mode: off\nverification:\n  rigor:\n    stub_detection: extreme\n",
			wantSub: "stub_detection",
		},
		{
			name:    "retired execution.default_executor with gates.mode omitted",
			body:    "execution:\n  default_executor: claude\n",
			wantSub: "execution.default_executor",
		},
		{
			name:    "retired execution.enforce_file_scope_pre_verify with gates.mode off",
			body:    "gates:\n  mode: off\nexecution:\n  enforce_file_scope_pre_verify: true\n",
			wantSub: "execution.enforce_file_scope_pre_verify",
		},
		{
			name:    "unknown execution key with gates.mode off",
			body:    "gates:\n  mode: off\nexecution:\n  mystery: 1\n",
			wantSub: "execution.mystery",
		},
		{
			name:    "block-list verify.env_allow with gates.mode omitted",
			body:    "verify:\n  env_allow:\n    - FOO\n",
			wantSub: "verify.env_allow",
		},
		{
			name:    "block-list verify.env_allow with gates.mode off",
			body:    "gates:\n  mode: off\nverify:\n  env_allow:\n    - FOO\n",
			wantSub: "verify.env_allow",
		},
		{
			name:    "unknown verify key with gates.mode off",
			body:    "gates:\n  mode: off\nverify:\n  env_allw: [FOO]\n",
			wantSub: "verify.env_allw",
		},
		{
			name:    "scalar verify section with gates.mode off",
			body:    "gates:\n  mode: off\nverify: true\n",
			wantSub: "verify",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			writeCfg(t, root, tc.body)
			for _, snap := range []Snapshot{Load(root), Resolve(root)} {
				if snap.VerificationMode != ModeEnforce {
					t.Errorf("VerificationMode = %q, want %q (snap=%+v)", snap.VerificationMode, ModeEnforce, snap)
				}
				if snap.VerificationOrigin != OriginInvalid {
					t.Errorf("VerificationOrigin = %q, want %q (snap=%+v)", snap.VerificationOrigin, OriginInvalid, snap)
				}
				if !snap.ConfigPresent {
					t.Errorf("ConfigPresent = false, want true (snap=%+v)", snap)
				}
				if snap.Error == "" {
					t.Fatalf("expected non-empty Error for %s", tc.name)
				}
				if !strings.Contains(snap.Error, tc.wantSub) {
					t.Errorf("Error %q does not mention %q", snap.Error, tc.wantSub)
				}
			}
		})
	}
}

func TestLoadAcceptsValidFullConfigWithModeOff(t *testing.T) {
	root := t.TempDir()
	body := `gates:
  mode: off
execution:
  command_timeout: 600
verify:
  env_allow: [FOO, BAR]
verification:
  diff_coverage:
    enforce: false
    measure: true
    min_ratio: 0.5
  rigor:
    enabled: true
    stub_detection: hard
`
	writeCfg(t, root, body)
	snap := Load(root)
	if snap.VerificationMode != ModeOff || snap.VerificationOrigin != OriginConfig || snap.Error != "" {
		t.Fatalf("valid full config = %+v, want off/config with no error", snap)
	}
}

func TestRetiredHookGateModeIsRefusedWithPathKeyAndLine(t *testing.T) {
	body := "gates:\n  mode: off\nexecution:\n  hook_gate:\n    mode: enforce\n"

	layer, err := flags.ParseConfigLayer(strings.NewReader(body))
	if err != nil {
		t.Fatalf("ParseConfigLayer: %v", err)
	}
	cfgPath := "/tmp/repo/.devcouncil/config.yaml"
	_, err = ParseVerificationLayer(cfgPath, layer)
	if err == nil {
		t.Fatal("ParseVerificationLayer accepted retired execution.hook_gate.mode: enforce")
	}
	for _, want := range []string{cfgPath, "execution.hook_gate.mode", "line 5", "retired", "remove"} {
		if !strings.Contains(err.Error(), want) {
			t.Errorf("ParseVerificationLayer error %q does not contain %q", err.Error(), want)
		}
	}

	root := t.TempDir()
	writeCfg(t, root, body)
	expectedPath := filepath.Join(root, ".devcouncil", "config.yaml")
	for _, snap := range []Snapshot{Load(root), Resolve(root)} {
		if snap.VerificationMode != ModeEnforce {
			t.Errorf("VerificationMode = %q, want %q (snap=%+v)", snap.VerificationMode, ModeEnforce, snap)
		}
		if snap.VerificationOrigin != OriginInvalid {
			t.Errorf("VerificationOrigin = %q, want %q (snap=%+v)", snap.VerificationOrigin, OriginInvalid, snap)
		}
		if snap.Error == "" {
			t.Fatalf("Load/Resolve accepted retired execution.hook_gate.mode: enforce (snap=%+v)", snap)
		}
		for _, want := range []string{expectedPath, "execution.hook_gate.mode", "line 5", "retired", "remove"} {
			if !strings.Contains(snap.Error, want) {
				t.Errorf("snap.Error %q does not contain %q", snap.Error, want)
			}
		}
	}
}
