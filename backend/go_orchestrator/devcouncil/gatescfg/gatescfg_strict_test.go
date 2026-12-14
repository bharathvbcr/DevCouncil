package gatescfg

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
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
