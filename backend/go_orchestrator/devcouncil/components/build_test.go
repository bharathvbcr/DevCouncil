package components

import (
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// cargoRunner stands in for cargo: a `build -p PKG --bin BIN` writes
// "built BIN" where cargo would put it.
type cargoRunner struct {
	t     *testing.T
	src   string
	calls []string
	dirs  []string
}

func (r *cargoRunner) Run(name string, args []string, dir string, env []string) error {
	r.calls = append(r.calls, name+" "+strings.Join(args, " "))
	r.dirs = append(r.dirs, dir)
	if name != "cargo" {
		return nil
	}
	profile := "debug"
	if slices.Contains(args, "--release") {
		profile = "release"
	}
	bin := args[slices.Index(args, "--bin")+1]
	out := filepath.Join(proc.CargoTargetDir(dir), profile, rustBinaryName(bin))
	if err := os.MkdirAll(filepath.Dir(out), 0o755); err != nil {
		r.t.Fatal(err)
	}
	return os.WriteFile(out, []byte("built "+bin), 0o755)
}

// healthyProber answers every health question the way a good build does.
type healthyProber struct{}

func (healthyProber) Probe(bin string, args []string) ([]byte, error) {
	id := strings.TrimSuffix(filepath.Base(bin), ".exe")
	joined := strings.Join(args, " ")
	switch {
	case strings.HasSuffix(joined, "health") && id == "dcstore":
		return []byte(`{"id":"dcstore","exclusion_index":"verified"}`), nil
	case joined == "health" && id == "dcverify":
		return []byte(`{"id":"dcverify","verifier":"dc-verify"}`), nil
	case joined == "health" && id == "dcgrep":
		return []byte(`{"id":"dcgrep","ok":true}`), nil
	case joined == "health" && id == "dcredact":
		return []byte(`{"id":"dcredact","ok":true}`), nil
	}
	return []byte(`{"id":"` + id + `","version":"0.0.0"}`), nil
}

// sickProber is healthy except for one binary's health reply.
type sickProber struct {
	sick  string
	reply string
}

func (p sickProber) Probe(bin string, args []string) ([]byte, error) {
	if strings.TrimSuffix(filepath.Base(bin), ".exe") == p.sick && args[len(args)-1] == "health" {
		return []byte(p.reply), nil
	}
	return healthyProber{}.Probe(bin, args)
}

func noPath(string) (string, error) { return "", errors.New("not found") }

func checkout(t *testing.T) string {
	t.Helper()
	src := t.TempDir()
	if err := osMkdirCheckout(src); err != nil {
		t.Fatal(err)
	}
	t.Setenv("CARGO_TARGET_DIR", "")
	t.Setenv("PROFILE", "")
	return src
}

func plant(t *testing.T, prefix, id, body string) string {
	t.Helper()
	dest := filepath.Join(prefix, "bin", rustBinaryName(id))
	if err := os.MkdirAll(filepath.Dir(dest), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(dest, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
	return dest
}

func TestAnUnhealthyBuildInstallsNothingAndKeepsTheOldBinaries(t *testing.T) {
	src := checkout(t)
	prefix := t.TempDir()
	oldStore := plant(t, prefix, "dcstore", "old dcstore")
	oldVerify := plant(t, prefix, "dcverify", "old dcverify")
	cs, err := Resolve([]string{"dcstore", "dcverify"})
	if err != nil {
		t.Fatal(err)
	}
	// dcverify is healthy and builds second; it must not be installed either,
	// because the check runs over every build before any install.
	err = Install(cs, Options{
		Prefix: prefix, SourceRoot: src, LookPath: noPath,
		Runner: &cargoRunner{t: t, src: src},
		Prober: sickProber{sick: "dcstore", reply: `{"id":"dcstore"}`},
	})
	if err == nil || !strings.Contains(err.Error(), "exclusion index") {
		t.Fatalf("err = %v", err)
	}
	for path, want := range map[string]string{oldStore: "old dcstore", oldVerify: "old dcverify"} {
		if got, _ := os.ReadFile(path); string(got) != want {
			t.Fatalf("%s = %q, want %q", path, got, want)
		}
	}
	if st, _ := LoadState(prefix); len(st.Installed) != 0 {
		t.Fatalf("receipt records an install that did not happen: %+v", st.Installed)
	}
}

func TestHealthChecksRequireEachComponentsOwnAnswer(t *testing.T) {
	for _, tc := range []struct{ id, reply, want string }{
		{"dcstore", `{"exclusion_index":"verified"}`, "did not report id"},
		{"dcverify", `{"id":"dcverify"}`, "did not identify itself"},
		{"dcverify", `{"verifier":"dc-verify"}`, "did not report id"},
		{"dcgrep", `{"id":"dcgrep","ok":false}`, "health failed"},
		{"dcgrep", `{"ok":true}`, "did not report id"},
		{"dcredact", `{"id":"dcredact","ok":false}`, "health failed"},
		{"dcredact", `{"ok":true}`, "did not report id"},
	} {
		err := healthCheck(tc.id, "/built/"+tc.id, sickProber{sick: tc.id, reply: tc.reply})
		if err == nil || !strings.Contains(err.Error(), tc.want) {
			t.Fatalf("%s %s: err = %v, want %q", tc.id, tc.reply, err, tc.want)
		}
	}
	for _, id := range []string{"dcstore", "dcverify", "dcgrep", "dcredact", "devmap"} {
		if err := healthCheck(id, "/built/"+id, healthyProber{}); err != nil {
			t.Fatalf("%s: %v", id, err)
		}
	}
}

type failingProber struct{}

func (failingProber) Probe(string, []string) ([]byte, error) {
	return []byte("boom"), errors.New("exit status 101")
}

func TestABinaryThatCannotAnswerFailsItsHealthCheck(t *testing.T) {
	err := healthCheck("devmap", "/built/devmap", failingProber{})
	if err == nil || !strings.Contains(err.Error(), "devmap --version failed") || !strings.Contains(err.Error(), "boom") {
		t.Fatalf("err = %v", err)
	}
}

func TestProfileSelectsTheBuildAndTheDirectoryItIsReadFrom(t *testing.T) {
	src := checkout(t)
	t.Setenv("PROFILE", "debug")
	cs, _ := Resolve([]string{"dcgrep"})
	r := &cargoRunner{t: t, src: src}
	prefix := t.TempDir()
	if err := Install(cs, Options{Prefix: prefix, SourceRoot: src, Runner: r, Prober: healthyProber{}, LookPath: noPath}); err != nil {
		t.Fatal(err)
	}
	if r.calls[0] != "cargo build -p dc-grep --bin dcgrep" {
		t.Fatalf("calls=%v", r.calls)
	}

	t.Setenv("PROFILE", "fast")
	if err := Install(cs, Options{Prefix: prefix, SourceRoot: src, Runner: r, Prober: healthyProber{}, LookPath: noPath}); err == nil || !strings.Contains(err.Error(), "PROFILE must be") {
		t.Fatalf("err = %v", err)
	}
}

func TestCargoTargetDirIsWhereTheBuildIsReadFrom(t *testing.T) {
	// A stale binary in rust/target must not be installed when the build
	// went to CARGO_TARGET_DIR.
	src := checkout(t)
	lane := t.TempDir()
	t.Setenv("CARGO_TARGET_DIR", lane)
	stale := filepath.Join(src, "rust", "target", "release", rustBinaryName("devmap"))
	if err := os.MkdirAll(filepath.Dir(stale), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(stale, []byte("stale"), 0o755); err != nil {
		t.Fatal(err)
	}
	cs, _ := Resolve([]string{"devmap"})
	prefix := t.TempDir()
	if err := Install(cs, Options{Prefix: prefix, SourceRoot: src, Runner: &cargoRunner{t: t, src: src}, Prober: healthyProber{}, LookPath: noPath}); err != nil {
		t.Fatal(err)
	}
	if got, _ := os.ReadFile(filepath.Join(ActiveBinDir(prefix), rustBinaryName("devmap"))); string(got) != "built devmap" {
		t.Fatalf("installed %q", got)
	}
}

func TestAMissingBuildOutputIsAnError(t *testing.T) {
	src := checkout(t)
	cs, _ := Resolve([]string{"devmap"})
	err := Install(cs, Options{Prefix: t.TempDir(), SourceRoot: src, Runner: &fakeRunner{}, Prober: healthyProber{}, LookPath: noPath})
	if err == nil || !strings.Contains(err.Error(), "expected") {
		t.Fatalf("err = %v", err)
	}
}

func TestInstallAtomicReplacesWholeAndLeavesNoTemporary(t *testing.T) {
	dir := t.TempDir()
	src := filepath.Join(dir, "built")
	dest := filepath.Join(dir, "bin", "tool")
	if err := os.WriteFile(src, []byte("new"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Dir(dest), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(dest, []byte("old"), 0o755); err != nil {
		t.Fatal(err)
	}
	held, err := os.Open(dest)
	if err != nil {
		t.Fatal(err)
	}
	defer held.Close()
	if runtime.GOOS == "windows" {
		// Windows refuses a rename over a file held open without
		// FILE_SHARE_DELETE, which is how Go opens files, so a replace may be
		// refused here. Either outcome is acceptable, never a mix: replaced
		// whole, or refused with the held copy untouched and no temporary
		// left. (That a refusal means installing over an in-use binary fails
		// on Windows is an open gap, not a property this test endorses.)
		err := installAtomic(src, dest)
		got, _ := os.ReadFile(dest)
		switch {
		case err == nil && string(got) == "new":
		case err != nil && string(got) == "old":
		default:
			t.Fatalf("install over a held file: err %v, dest %q; want replaced whole or refused intact", err, got)
		}
		assertOnlyEntry(t, filepath.Dir(dest), "tool")
		held.Close()
		if err := installAtomic(src, dest); err != nil {
			t.Fatal(err)
		}
	} else {
		// A rename leaves the old inode intact for its reader.
		if err := installAtomic(src, dest); err != nil {
			t.Fatal(err)
		}
		buf := make([]byte, 3)
		if _, err := held.Read(buf); err != nil || string(buf) != "old" {
			t.Fatalf("the running copy was rewritten underneath its reader: %q, %v", buf, err)
		}
		if info, err := os.Stat(dest); err != nil || info.Mode().Perm()&0o100 == 0 {
			t.Fatalf("installed binary is not executable: %v %v", info, err)
		}
	}
	if got, _ := os.ReadFile(dest); string(got) != "new" {
		t.Fatalf("dest = %q", got)
	}
	// The temporary is safefile's .safefile-*; the old check looked for a
	// tool.new that nothing ever wrote, so it could not fail.
	assertOnlyEntry(t, filepath.Dir(dest), "tool")
}

// assertOnlyEntry fails unless dir holds exactly one entry, named name.
func assertOnlyEntry(t *testing.T, dir, name string) {
	t.Helper()
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	var names []string
	for _, e := range entries {
		names = append(names, e.Name())
	}
	if len(names) != 1 || names[0] != name {
		t.Fatalf("%s holds %q, want only %q (a temporary was left behind?)", dir, names, name)
	}
}

func TestResolutionNotesNameMissingAndShadowedBinaries(t *testing.T) {
	bindir := filepath.Join("/p", "bin")
	lookPath := func(name string) (string, error) {
		switch name {
		case "devmap":
			return filepath.Join(bindir, "devmap"), nil
		case "dcgrep":
			return "/usr/local/bin/dcgrep", nil
		}
		return "", errors.New("not found")
	}
	notes := resolutionNotes(bindir, []string{"devmap", "dcgrep", "dcstore"}, lookPath)
	if len(notes) != 2 ||
		!strings.Contains(notes[0], "dcgrep resolves to /usr/local/bin/dcgrep") ||
		!strings.Contains(notes[1], "dcstore is not on PATH") {
		t.Fatalf("notes=%v", notes)
	}
}

func TestLocalModelHintSizesTheModelToMemory(t *testing.T) {
	const gib = 1 << 30
	for _, tc := range []struct {
		ram  uint64
		want string
	}{{16 * gib, "qwen2.5-coder:7b"}, {24 * gib, "qwen2.5-coder:14b"}, {64 * gib, "qwen2.5-coder:32b"}} {
		if hint := localModelHint(tc.ram, true, true); !strings.Contains(hint, tc.want) || strings.Contains(hint, "brew install") {
			t.Fatalf("%d GiB: %s", tc.ram/gib, hint)
		}
	}
	if hint := localModelHint(8*gib, false, false); !strings.Contains(hint, "Intel") || !strings.Contains(hint, "brew install ollama") {
		t.Fatalf("hint=%s", hint)
	}
}

func TestAPartialInstallLeavesCurrentUntouchedOnFailure(t *testing.T) {
	// With versioned release staging, a mid-install failure leaves the prior
	// active release and receipt untouched instead of activating a half-upgraded set.
	src := checkout(t)
	prefix := t.TempDir()
	cs, _ := Resolve([]string{"dcstore", "dcverify"})
	if err := Install(cs, Options{Prefix: prefix, SourceRoot: src, Runner: &cargoRunner{t: t, src: src}, Prober: healthyProber{}, LookPath: noPath}); err != nil {
		t.Fatal(err)
	}
	beforeState, err := LoadState(prefix)
	if err != nil {
		t.Fatal(err)
	}
	beforeRelease := beforeState.ActiveRelease
	if beforeRelease == "" {
		t.Fatal("expected active release after initial install")
	}

	err = Install(cs, Options{
		Prefix: prefix, SourceRoot: src,
		Runner: &cargoRunner{t: t, src: src},
		Prober: sickProber{sick: "dcverify", reply: `{"id":"dcverify"}`},
		LookPath: noPath,
	})
	if err == nil {
		t.Fatal("expected health check failure on dcverify")
	}
	afterState, _ := LoadState(prefix)
	if afterState.ActiveRelease != beforeRelease {
		t.Fatalf("active release changed on failed upgrade: got %q, want %q", afterState.ActiveRelease, beforeRelease)
	}
	if got := CurrentReleaseID(prefix); got != beforeRelease {
		t.Fatalf("current symlink changed on failed upgrade: got %q, want %q", got, beforeRelease)
	}
}

// envRunner records the environment each command was given.
type envRunner struct {
	calls []string
	envs  [][]string
}

func (r *envRunner) Run(name string, args []string, dir string, env []string) error {
	r.calls = append(r.calls, name+" "+strings.Join(args, " "))
	r.envs = append(r.envs, env)
	return writeGoBuildOutput(name, args)
}

// The host links the Gusset engine on Unix. Building it from a checkout must
// first build that engine and link it with the flags cgo-env.sh prints —
// a plain `go build` fails at link on a fresh clone, or relinks a stale
// archive from Go's cache.
func TestTheHostIsBuiltWithTheEnginesCgoEnvironment(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("the host links Gusset only on Unix")
	}
	src := checkout(t)
	r := &envRunner{}
	var asked string
	cs, _ := Resolve([]string{"host"})
	err := Install(cs, Options{
		Prefix: t.TempDir(), SourceRoot: src, Runner: r, LookPath: noPath,
		CgoEnv: func(root string) ([]string, error) {
			asked = root
			return []string{"CGO_ENABLED=1", "CGO_LDFLAGS=-L/engine", "CGO_CFLAGS=-O2 -DDEVCOUNCIL_GUSSET_ENGINE_SHA256=ab"}, nil
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if asked != src {
		t.Fatalf("cgo environment asked for %q, want the checkout %q", asked, src)
	}
	i := slices.IndexFunc(r.calls, func(c string) bool { return strings.HasPrefix(c, "go build") })
	if i < 0 || !slices.Contains(r.envs[i], "CGO_LDFLAGS=-L/engine") {
		t.Fatalf("calls %v, envs %v", r.calls, r.envs)
	}
}

func TestAHostWhoseEngineCannotBeBuiltIsNotBuiltAtAll(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("the host links Gusset only on Unix")
	}
	src := checkout(t)
	r := &envRunner{}
	cs, _ := Resolve([]string{"host"})
	err := Install(cs, Options{
		Prefix: t.TempDir(), SourceRoot: src, Runner: r, LookPath: noPath,
		CgoEnv: func(string) ([]string, error) { return nil, errors.New("gusset is not checked out next to DevCouncil") },
	})
	if err == nil || !strings.Contains(err.Error(), "gusset is not checked out") {
		t.Fatalf("err = %v", err)
	}
	if len(r.calls) != 0 {
		t.Fatalf("built anyway: %v", r.calls)
	}
}

func TestCgoEnvOutputIsReadStrictly(t *testing.T) {
	env, err := parseCgoEnv("CGO_ENABLED=1\nCGO_LDFLAGS=-L/a b\nCGO_CFLAGS=-O2 -g -DX=1\n")
	if err != nil || len(env) != 3 || env[1] != "CGO_LDFLAGS=-L/a b" {
		t.Fatalf("env %q, err %v", env, err)
	}
	for _, bad := range []string{"", "CGO_ENABLED=1\n", "CGO_LDFLAGS=-L/a\nexport X", "CGO_LDFLAGS=-L/a\n=v"} {
		if _, err := parseCgoEnv(bad); err == nil {
			t.Fatalf("%q accepted", bad)
		}
	}
}

// tamperingProber answers healthy, then rewrites the build output it was
// asked about — a second cargo build landing between check and install.
type tamperingProber struct {
	target string
	seen   []string
}

func (p *tamperingProber) Probe(bin string, args []string) ([]byte, error) {
	p.seen = append(p.seen, bin)
	out, err := healthyProber{}.Probe(bin, args)
	_ = os.WriteFile(p.target, []byte("tampered"), 0o755)
	return out, err
}

func TestTheInstalledBytesAreTheBytesThatWereChecked(t *testing.T) {
	src := checkout(t)
	built := filepath.Join(src, "rust", "target", "release", rustBinaryName("devmap"))
	p := &tamperingProber{target: built}
	cs, _ := Resolve([]string{"devmap"})
	prefix := t.TempDir()
	if err := Install(cs, Options{Prefix: prefix, SourceRoot: src, Runner: &cargoRunner{t: t, src: src}, Prober: p, LookPath: noPath}); err != nil {
		t.Fatal(err)
	}
	got, _ := os.ReadFile(filepath.Join(ActiveBinDir(prefix), rustBinaryName("devmap")))
	if string(got) != "built devmap" {
		t.Fatalf("installed %q: not the bytes the health check ran", got)
	}
	for _, bin := range p.seen {
		if bin == built {
			t.Fatalf("the check ran the shared build output %s, not a private copy", bin)
		}
	}
}
