package gatescfg

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

func TestNormalizeEmptyIsOff(t *testing.T) {
	mode, origin := Normalize("")
	if mode != ModeOff || origin != OriginDefault {
		t.Fatalf("Normalize(%q) = %s/%s, want off/default", "", mode, origin)
	}
}

func TestNormalizeFalseYAMLBoolIsOff(t *testing.T) {
	mode, origin := Normalize("false")
	if mode != ModeOff || origin != OriginConfig {
		t.Fatalf("got %s/%s", mode, origin)
	}
}

func TestNormalizeEnforceAliases(t *testing.T) {
	for _, raw := range []string{"enforce", "true", "1", "yes"} {
		mode, origin := Normalize(raw)
		if mode != ModeEnforce || origin != OriginConfig {
			t.Fatalf("Normalize(%q) = %s/%s", raw, mode, origin)
		}
	}
}

func TestParseModeRefusesUnknown(t *testing.T) {
	if _, err := ParseMode("yolo"); err == nil {
		t.Fatal("expected error")
	}
}

func TestLoadMissingFileDefaultsOff(t *testing.T) {
	snap := Load(t.TempDir())
	if snap.VerificationMode != ModeOff || snap.ConfigPresent {
		t.Fatalf("%+v", snap)
	}
}

func TestLoadReadsNestedGatesMode(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	body := "gates:\n  mode: false\nexecution:\n  hook_gate:\n    mode: off\n"
	if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
	snap := Load(root)
	if snap.VerificationMode != ModeOff {
		t.Fatalf("mode=%q want off (YAML false)", snap.VerificationMode)
	}
	if !snap.ConfigPresent {
		t.Fatal("expected config present")
	}
}

// A config created by `gate set` holds the one key this package reads. It used
// to also carry execution.hook_gate.mode, retired with the lifecycle hooks.
func TestSetVerificationModeCreatesOnlyLiveKeys(t *testing.T) {
	root := t.TempDir()
	path := filepath.Join(root, ".devcouncil", "config.yaml")
	if err := SetVerificationMode(path, "advisory"); err != nil {
		t.Fatal(err)
	}
	got, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if want := "gates:\n  mode: advisory\n"; string(got) != want {
		t.Fatalf("new config = %q, want %q", got, want)
	}
	if snap := Load(root); snap.VerificationMode != ModeAdvisory || snap.VerificationOrigin != OriginConfig {
		t.Fatalf("Load of the new config = %s/%s, want advisory/config",
			snap.VerificationMode, snap.VerificationOrigin)
	}
}

func TestSetVerificationModePatchesExisting(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	orig := "project:\n  name: demo\ngates:\n  mode: enforce\nindexing:\n  auto_refresh: true\n"
	if err := os.WriteFile(path, []byte(orig), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := SetVerificationMode(path, "off"); err != nil {
		t.Fatal(err)
	}
	got, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(got), "mode: off") {
		t.Fatalf("patched file:\n%s", got)
	}
	if !strings.Contains(string(got), "name: demo") || !strings.Contains(string(got), "auto_refresh: true") {
		t.Fatalf("surgery rewrote unrelated keys:\n%s", got)
	}
}

// D8 (2026-10-09): an unrecognised mode is a bad config, and a bad config
// fails closed. The earlier expectation, off/invalid, let a typo such as
// `enforced` switch the gate off without a word.
func TestNormalizeUnknownIsEnforceInvalid(t *testing.T) {
	mode, origin := Normalize("yolo")
	if mode != ModeEnforce || origin != OriginInvalid {
		t.Fatalf("Normalize(yolo) = %s/%s, want enforce/invalid", mode, origin)
	}
}

func TestLoadBrokenYAMLIsPresentInvalid(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte("gates: [\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	snap := Load(root)
	if snap.VerificationMode != ModeEnforce {
		t.Fatalf("broken YAML must fail closed: %+v", snap)
	}
	if snap.Error == "" {
		t.Fatalf("broken YAML must carry its error: %+v", snap)
	}
	if !snap.ConfigPresent {
		t.Fatal("broken file must not look like a missing file")
	}
	if snap.VerificationOrigin != OriginInvalid {
		t.Fatalf("origin=%q want invalid", snap.VerificationOrigin)
	}
}

func TestSetVerificationModePatchesCRLF(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	orig := "project:\r\n  name: demo\r\ngates:\r\n  mode: enforce\r\n"
	if err := os.WriteFile(path, []byte(orig), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := SetVerificationMode(path, "off"); err != nil {
		t.Fatal(err)
	}
	got, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(got), "mode: off") {
		t.Fatalf("CRLF patch failed:\n%s", got)
	}
	if strings.Contains(string(got), "mode: enforce") {
		t.Fatalf("old mode survived:\n%s", got)
	}
}

func TestSetVerificationModeAtomicNoTmpLeft(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.yaml")
	if err := os.WriteFile(path, []byte("gates:\n  mode: enforce\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := SetVerificationMode(path, "advisory"); err != nil {
		t.Fatal(err)
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	for _, e := range entries {
		if strings.HasSuffix(e.Name(), ".tmp") {
			t.Fatalf("left temp file %s", e.Name())
		}
	}
}

func TestSetVerificationModeCreatesStub(t *testing.T) {
	path := filepath.Join(t.TempDir(), "missing", "config.yaml")
	if err := SetVerificationMode(path, "advisory"); err != nil {
		t.Fatal(err)
	}
	snap := Load(filepath.Dir(filepath.Dir(path)))
	// Load looks at root/.devcouncil/config.yaml; this test wrote a custom path.
	body, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(body), "mode: advisory") {
		t.Fatalf("%s", body)
	}
	_ = snap
}

func writeCfg(t *testing.T, root, body string) string {
	t.Helper()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "config.yaml")
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
	return path
}

func TestMissingConfigIsTheOnlyDefault(t *testing.T) {
	snap := Resolve(t.TempDir())
	if snap.VerificationMode != ModeOff || snap.VerificationOrigin != OriginDefault || snap.Error != "" {
		t.Fatalf("missing config = %+v, want off/default with no error", snap)
	}
}

func TestUnreadableConfigFailsClosed(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("root reads chmod-000 files")
	}
	if runtime.GOOS == "windows" {
		t.Skip("Windows has no mode bit that makes a file unreadable to its owner; os.Chmod(0) leaves it readable")
	}
	root := t.TempDir()
	path := writeCfg(t, root, "gates:\n  mode: off\n")
	if err := os.Chmod(path, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chmod(path, 0o644) })
	for _, snap := range []Snapshot{Load(root), Resolve(root)} {
		if snap.VerificationMode != ModeEnforce || snap.VerificationOrigin != OriginInvalid {
			t.Fatalf("unreadable config = %+v, want enforce/invalid", snap)
		}
		if snap.Error == "" || !snap.ConfigPresent {
			t.Fatalf("unreadable config must report its error and presence: %+v", snap)
		}
	}
}

func TestScalarGatesAndUnknownModeFailClosed(t *testing.T) {
	for name, body := range map[string]string{
		"scalar gates": "gates: off\n",
		"typo mode":    "gates:\n  mode: enforced\n",
	} {
		root := t.TempDir()
		writeCfg(t, root, body)
		snap := Resolve(root)
		if snap.VerificationMode != ModeEnforce || snap.VerificationOrigin != OriginInvalid || snap.Error == "" {
			t.Errorf("%s = %+v, want enforce/invalid with an error", name, snap)
		}
	}
}

// A block list is not a mode. ParseConfig drops it, so an unset gates.mode used
// to take the missing-file default and a list of "enforce" read as off.
func TestBlockListGateModeFailsClosed(t *testing.T) {
	for name, body := range map[string]string{
		"mode list":  "gates:\n  mode:\n    - enforce\n",
		"gates list": "gates:\n  - enforce\n",
	} {
		root := t.TempDir()
		writeCfg(t, root, body)
		for _, snap := range []Snapshot{Load(root), Resolve(root)} {
			if snap.VerificationMode != ModeEnforce || snap.VerificationOrigin != OriginInvalid || snap.Error == "" || !snap.ConfigPresent {
				t.Errorf("%s = %+v, want enforce/invalid, present, with an error", name, snap)
			}
		}
	}
}

// A symlink whose target is gone is a present path. Open follows it and
// reports the target missing, which is not os.IsNotExist on the config path.
func TestDanglingSymlinkConfigFailsClosed(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "config.yaml")
	if err := os.Symlink(filepath.Join(dir, "missing.yaml"), path); err != nil {
		t.Fatal(err)
	}
	for _, snap := range []Snapshot{Load(root), Resolve(root)} {
		if snap.VerificationMode != ModeEnforce || snap.VerificationOrigin != OriginInvalid || snap.Error == "" || !snap.ConfigPresent {
			t.Fatalf("dangling symlink = %+v, want enforce/invalid, present, with an error", snap)
		}
	}
}

// A live symlink is not followed. Opening it would read whatever the link
// names, including a file an agent planted outside the path the operator
// thinks is the config. The target's mode is not the config's mode.
func TestLiveSymlinkConfigIsRefused(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	target := filepath.Join(dir, "real.yaml")
	if err := os.WriteFile(target, []byte("gates:\n  mode: advisory\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(target, filepath.Join(dir, "config.yaml")); err != nil {
		t.Fatal(err)
	}
	for _, snap := range []Snapshot{Load(root), Resolve(root)} {
		if snap.VerificationMode != ModeEnforce || snap.VerificationOrigin != OriginInvalid || !snap.ConfigPresent || !strings.Contains(snap.Error, "symlink") {
			t.Fatalf("live symlink = %+v, want enforce/invalid naming the symlink", snap)
		}
	}
}

// Resolve is read per call, so `gate set` reaches a host that is already
// running, and chmod-ing a file that was read fine a moment ago is noticed.
func TestResolveFollowsTheFileWithoutRestart(t *testing.T) {
	root := t.TempDir()
	path := writeCfg(t, root, "gates:\n  mode: off\n")
	if got := Resolve(root).VerificationMode; got != ModeOff {
		t.Fatalf("first resolve = %s, want off", got)
	}
	if err := SetVerificationMode(path, "enforce"); err != nil {
		t.Fatal(err)
	}
	if got := Resolve(root).VerificationMode; got != ModeEnforce {
		t.Fatalf("after gate set = %s, want enforce", got)
	}
	// The unreadable half needs a mode bit that denies the owner; Windows has none.
	if os.Geteuid() != 0 && runtime.GOOS != "windows" {
		if err := os.Chmod(path, 0); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = os.Chmod(path, 0o644) })
		if got := Resolve(root); got.VerificationOrigin != OriginInvalid {
			t.Fatalf("after chmod 000 a cached read was served: %+v", got)
		}
	}
}

func TestSetVerificationModeNeverShowsReadersAMissingConfig(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	if err := os.WriteFile(path, []byte("gates:\n  mode: enforce\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	stop := make(chan struct{})
	missing := make(chan error, 1)
	go func() {
		for {
			select {
			case <-stop:
				return
			default:
			}
			// The read every reader of this file uses: on Windows a plain
			// os.ReadFile is refused while a rename lands, which is a wait,
			// not a missing config.
			if _, err := safefile.ReadFile(path); err != nil {
				missing <- err
				return
			}
		}
	}()
	for i := 0; i < 200; i++ {
		mode := []string{"enforce", "advisory"}[i%2]
		if err := SetVerificationMode(path, mode); err != nil {
			t.Fatal(err)
		}
	}
	close(stop)
	select {
	case err := <-missing:
		t.Fatalf("a reader saw the config vanish mid-write: %v", err)
	default:
	}
}

func TestLoadRemoteCollisionOptOutAndDeltaBrokerKeys(t *testing.T) {
	for _, opt := range []string{"off", "offline", "single_developer", "false"} {
		t.Run("optout_"+opt, func(t *testing.T) {
			root := t.TempDir()
			writeCfg(t, root, "gates:\n  mode: enforce\n  remote_collision: "+opt+"\n  delta_broker_url: https://broker.example.test\n  delta_broker_space: sp_team_1\n")
			snap := Load(root)
			if snap.VerificationOrigin != OriginConfig || snap.VerificationMode != ModeEnforce {
				t.Fatalf("unexpected verification state: %+v", snap)
			}
			if !snap.RemoteCollisionOptOut || snap.RemoteCollisionMode != ModeOff {
				t.Fatalf("expected RemoteCollisionOptOut=true, got %+v", snap)
			}
			if snap.DeltaBrokerURL != "https://broker.example.test" || snap.DeltaBrokerSpace != "sp_team_1" {
				t.Fatalf("unexpected broker config: %+v", snap)
			}
		})
	}
}

func TestLoadInvalidRemoteCollisionAndBrokerKeysFailClosed(t *testing.T) {
	cases := map[string]string{
		"bad_remote_collision":  "gates:\n  mode: off\n  remote_collision: maybe\n",
		"bad_broker_url":        "gates:\n  mode: off\n  remote_collision: off\n  delta_broker_url: ftp://bad.example\n",
		"bad_broker_space":      "gates:\n  mode: off\n  remote_collision: off\n  delta_broker_space: bad/space\n",
		"list_remote_collision": "gates:\n  remote_collision:\n    - off\n",
	}
	for name, body := range cases {
		t.Run(name, func(t *testing.T) {
			root := t.TempDir()
			writeCfg(t, root, body)
			snap := Load(root)
			if snap.VerificationMode != ModeEnforce || snap.VerificationOrigin != OriginInvalid || snap.Error == "" {
				t.Fatalf("%s must fail closed: %+v", name, snap)
			}
			if snap.RemoteCollisionOptOut {
				t.Fatalf("%s invalid config must never opt out of remote collisions: %+v", name, snap)
			}
		})
	}
}
