package components

// scripts/install.sh is a bootstrap: it builds the host and hands its
// arguments to `devcouncil install`. What it decides on its own — that Go is
// required, that --uninstall picks the verb, that the checkout is named, that
// the host's exit status is its own — is tested here against a stand-in `go`.
// What the installer does with the arguments is tested where it is decided:
// install_test.go, build_test.go and cmd/devcouncil/install_test.go.

import (
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version"
)

func repoRoot(t *testing.T) string {
	t.Helper()
	wd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	for dir := wd; ; {
		if looksLikeCheckout(dir) {
			return dir
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			t.Skip("not running from a DevCouncil checkout")
		}
		dir = parent
	}
}

// fakeGo is a `go` whose `build -o OUT` writes an installer that prints
// DEVCOUNCIL_ROOT and then each argument on its own line, and exits with
// $FAKE_HOST_EXIT. It records its own arguments in $FAKE_GO_LOG.
const fakeGo = `#!/bin/sh
printf '%s\n' "$@" > "$FAKE_GO_LOG"
out=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = -o ]; then out="$2"; fi
  shift
done
[ -n "$out" ] || exit 9
cat > "$out" <<'HOST'
#!/bin/sh
printf 'root=%s\n' "$DEVCOUNCIL_ROOT"
printf '%s\n' "$@"
exit "${FAKE_HOST_EXIT:-0}"
HOST
chmod +x "$out"
`

type bootstrapRun struct {
	code   int
	out    string
	goArgs []string
}

func runBootstrap(t *testing.T, env []string, args ...string) bootstrapRun {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("posix bootstrap")
	}
	root := repoRoot(t)
	bin := t.TempDir()
	if err := os.WriteFile(filepath.Join(bin, "go"), []byte(fakeGo), 0o755); err != nil {
		t.Fatal(err)
	}
	log := filepath.Join(t.TempDir(), "go.args")
	cmd := exec.Command("sh", append([]string{filepath.Join(root, "scripts", "install.sh")}, args...)...)
	cmd.Env = append(os.Environ(), "PATH="+bin+string(os.PathListSeparator)+os.Getenv("PATH"), "FAKE_GO_LOG="+log)
	cmd.Env = append(cmd.Env, env...)
	out, err := cmd.CombinedOutput()
	code := 0
	if exit, ok := err.(*exec.ExitError); ok {
		code = exit.ExitCode()
	} else if err != nil {
		t.Fatal(err)
	}
	logged, _ := os.ReadFile(log)
	return bootstrapRun{code: code, out: string(out), goArgs: strings.Fields(string(logged))}
}

func TestBootstrapBuildsTheHostFromThisCheckoutAndHandsItEveryArgument(t *testing.T) {
	root := repoRoot(t)
	r := runBootstrap(t, nil, "--only=devmap", "--prefix", "/x y", "--dry-run")
	if r.code != 0 {
		t.Fatalf("exit %d:\n%s", r.code, r.out)
	}
	want := "root=" + root + "\ninstall\n--only=devmap\n--prefix\n/x y\n--dry-run\n"
	if r.out != want {
		t.Fatalf("host saw:\n%s\nwant:\n%s", r.out, want)
	}
	gotGo := strings.Join(r.goArgs, " ")
	if !strings.HasPrefix(gotGo, "-C "+filepath.Join(root, "backend", "go_orchestrator")+" build -o ") ||
		!strings.HasSuffix(gotGo, " ./cmd/dcinstall") {
		t.Fatalf("go %s", gotGo)
	}
}

func TestBootstrapUninstallPicksTheVerbWhereverItAppears(t *testing.T) {
	for _, args := range [][]string{
		{"--uninstall", "dcgrep", "--yes"},
		{"dcgrep", "--uninstall", "--yes"},
	} {
		r := runBootstrap(t, nil, args...)
		if r.code != 0 || !strings.HasSuffix(r.out, "\nuninstall\ndcgrep\n--yes\n") {
			t.Fatalf("%v: exit %d, host saw:\n%s", args, r.code, r.out)
		}
	}
}

func TestBootstrapPassesHelpThroughToTheOneHelpText(t *testing.T) {
	r := runBootstrap(t, nil, "--help")
	if r.code != 0 || !strings.HasSuffix(r.out, "\ninstall\n--help\n") {
		t.Fatalf("exit %d, host saw:\n%s", r.code, r.out)
	}
}

func TestBootstrapExitsWithTheHostsStatus(t *testing.T) {
	r := runBootstrap(t, []string{"FAKE_HOST_EXIT=3"}, "uv")
	if r.code != 3 {
		t.Fatalf("exit %d, want the host's 3:\n%s", r.code, r.out)
	}
}

// noGoOutput runs a bootstrap that must fail for want of Go and returns what
// it printed.
func noGoOutput(t *testing.T, cmd *exec.Cmd) string {
	t.Helper()
	out, err := cmd.CombinedOutput()
	exit, ok := err.(*exec.ExitError)
	if !ok || exit.ExitCode() != 1 {
		t.Fatalf("err = %v:\n%s", err, out)
	}
	if !strings.Contains(string(out), "go is required") || !strings.Contains(string(out), "cargo install --git") {
		t.Fatalf("output:\n%s", out)
	}
	return string(out)
}

// noGoShell is scripts/install.sh of the checkout at root under an empty PATH:
// `command -v go` is a shell builtin and must fail before the script needs any
// external tool.
func noGoShell(t *testing.T, root string) *exec.Cmd {
	t.Helper()
	cmd := exec.Command("/bin/sh", filepath.Join(root, "scripts", "install.sh"), "devmap")
	cmd.Env = []string{"PATH=" + t.TempDir()}
	return cmd
}

// noGoPowerShell is scripts/install.ps1 of the checkout at root with git on
// PATH and Go absent.
func noGoPowerShell(t *testing.T, root string) *exec.Cmd {
	t.Helper()
	var shell string
	for _, name := range []string{"powershell", "pwsh"} {
		if path, err := exec.LookPath(name); err == nil {
			shell = path
			break
		}
	}
	if shell == "" {
		t.Skip("no PowerShell")
	}
	git, err := exec.LookPath("git")
	if err != nil {
		t.Skip("no git")
	}
	bin := filepath.Dir(git)
	if runtime.GOOS == "windows" {
		if _, err := os.Stat(filepath.Join(bin, "go.exe")); err == nil {
			t.Skip("git and go share a directory")
		}
	} else {
		bin = t.TempDir()
		if err := os.Symlink(git, filepath.Join(bin, "git")); err != nil {
			t.Fatal(err)
		}
	}
	args := []string{"-NoProfile", "-NonInteractive"}
	if runtime.GOOS == "windows" {
		args = append(args, "-ExecutionPolicy", "Bypass")
	}
	cmd := exec.Command(shell, append(args, "-File", filepath.Join(root, "scripts", "install.ps1"))...)
	cmd.Env = append(os.Environ(), "PATH="+bin)
	return cmd
}

func gitIn(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", append([]string{
		"-C", dir, "-c", "user.name=t", "-c", "user.email=t@example.invalid",
		"-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false",
	}, args...)...)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
	return strings.TrimSpace(string(out))
}

// bootstrapTree writes a tree holding both bootstraps and a version.go that
// says 9.8.7.
func bootstrapTree(t *testing.T, dir string) {
	t.Helper()
	files := map[string][]byte{
		"backend/go_orchestrator/devcouncil/version/version.go": []byte("package version\n\nconst Version = \"9.8.7\"\n"),
	}
	for _, name := range []string{"scripts/install.sh", "scripts/install.ps1"} {
		raw, err := os.ReadFile(filepath.Join(repoRoot(t), filepath.FromSlash(name)))
		if err != nil {
			t.Fatal(err)
		}
		files[name] = raw
	}
	for name, raw := range files {
		path := filepath.Join(dir, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, raw, 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

func bootstrapClone(t *testing.T) string {
	t.Helper()
	dir := filepath.Join(t.TempDir(), "clone")
	bootstrapTree(t, dir)
	gitIn(t, dir, "init", "-q")
	gitIn(t, dir, "checkout", "-q", "-b", "topic/x")
	gitIn(t, dir, "add", "-A")
	gitIn(t, dir, "commit", "-q", "-m", "one")
	return dir
}

func TestBootstrapWithoutGoSaysSoAndNamesTheCargoRoute(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("posix bootstrap")
	}
	root := repoRoot(t)
	if _, err := os.Stat(filepath.Join(root, ".git")); err != nil {
		t.Skip("not a git checkout")
	}
	out := noGoOutput(t, noGoShell(t, root))
	// The route it names is pinned to this checkout's release when this clone
	// has that tag and to its commit when not, never the default branch.
	want := "--rev " + gitIn(t, root, "rev-parse", "HEAD") + " "
	tag := "v" + version.Version
	if gitIn(t, root, "tag", "--list", tag) != "" {
		want = "--tag " + tag + " "
	}
	if !strings.Contains(out, want) {
		t.Fatalf("the cargo route is not pinned (%q):\n%s", want, out)
	}
}

// version.go is raised before the release is tagged, so between releases its
// tag, and the installer that release would carry, do not exist. The routes
// printed without Go must be ones that can work.
func TestBootstrapWithoutGoNamesOnlyATagThisCloneHas(t *testing.T) {
	const tagged, commit, unpinned = "tag", "commit", "unpinned"
	worktree := func(t *testing.T, clone string) string {
		dir := filepath.Join(t.TempDir(), "linked")
		gitIn(t, clone, "worktree", "add", "-q", "-b", "topic/y", dir)
		return dir
	}
	cases := []struct {
		name  string
		setup func(t *testing.T) string
		want  string
	}{
		{"untagged", bootstrapClone, commit},
		{"another tag only", func(t *testing.T) string {
			dir := bootstrapClone(t)
			gitIn(t, dir, "tag", "v9.8.70")
			gitIn(t, dir, "tag", "v9.8.6")
			gitIn(t, dir, "pack-refs", "--all")
			return dir
		}, commit},
		{"untagged, detached", func(t *testing.T) string {
			dir := bootstrapClone(t)
			gitIn(t, dir, "checkout", "-q", "--detach")
			return dir
		}, commit},
		{"untagged linked worktree", func(t *testing.T) string {
			return worktree(t, bootstrapClone(t))
		}, commit},
		{"untagged linked worktree, packed", func(t *testing.T) string {
			clone := bootstrapClone(t)
			dir := worktree(t, clone)
			gitIn(t, clone, "pack-refs", "--all")
			return dir
		}, commit},
		{"tagged", func(t *testing.T) string {
			dir := bootstrapClone(t)
			gitIn(t, dir, "tag", "v9.8.7")
			return dir
		}, tagged},
		{"tagged, annotated and packed", func(t *testing.T) string {
			dir := bootstrapClone(t)
			gitIn(t, dir, "tag", "-a", "-m", "release", "v9.8.7")
			gitIn(t, dir, "pack-refs", "--all")
			return dir
		}, tagged},
		{"tagged linked worktree", func(t *testing.T) string {
			clone := bootstrapClone(t)
			gitIn(t, clone, "tag", "v9.8.7")
			return worktree(t, clone)
		}, tagged},
		{"source archive", func(t *testing.T) string {
			dir := t.TempDir()
			bootstrapTree(t, dir)
			return dir
		}, unpinned},
		{"source archive inside another repository", func(t *testing.T) string {
			outer := bootstrapClone(t)
			gitIn(t, outer, "tag", "v9.8.7")
			dir := filepath.Join(outer, "vendor", "devcouncil")
			bootstrapTree(t, dir)
			return dir
		}, unpinned},
		{"no commit yet", func(t *testing.T) string {
			dir := t.TempDir()
			bootstrapTree(t, dir)
			gitIn(t, dir, "init", "-q")
			return dir
		}, unpinned},
	}
	scripts := []struct {
		name, installer string
		command         func(*testing.T, string) *exec.Cmd
	}{
		{"sh", "devmap-cli-installer.sh", noGoShell},
		{"ps1", "devmap-cli-installer.ps1", noGoPowerShell},
	}
	for _, script := range scripts {
		for _, tc := range cases {
			t.Run(script.name+"/"+tc.name, func(t *testing.T) {
				if script.name == "sh" && runtime.GOOS == "windows" {
					t.Skip("posix bootstrap")
				}
				root := tc.setup(t)
				out := noGoOutput(t, script.command(t, root))
				var want, reject []string
				switch tc.want {
				case tagged:
					want = []string{"--tag v9.8.7 ", "/releases/download/v9.8.7/" + script.installer}
					reject = []string{"--rev", "releases/latest"}
				case commit:
					want = []string{"--rev " + gitIn(t, root, "rev-parse", "HEAD") + " "}
					reject = []string{"--tag", "/releases/", "v9.8.7"}
				case unpinned:
					want = []string{"--tag vX.Y.Z ", "/DevCouncil/tags"}
					reject = []string{"--rev", "/releases/", "v9.8.7"}
				}
				for _, s := range want {
					if !strings.Contains(out, s) {
						t.Errorf("missing %q", s)
					}
				}
				for _, s := range reject {
					if strings.Contains(out, s) {
						t.Errorf("must not say %q", s)
					}
				}
				if t.Failed() {
					t.Logf("output:\n%s", out)
				}
			})
		}
	}
}

func TestBootstrapLeavesNoTemporaryHostBehind(t *testing.T) {
	tmp := t.TempDir()
	r := runBootstrap(t, []string{"TMPDIR=" + tmp}, "host")
	if r.code != 0 {
		t.Fatalf("exit %d:\n%s", r.code, r.out)
	}
	entries, err := os.ReadDir(tmp)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 0 {
		t.Fatalf("bootstrap left %v in TMPDIR", entries)
	}
}

// DRY_RUN=1 was how the old scripts were asked to touch nothing. A bootstrap
// that dropped it would turn a rehearsal into a real install, so it becomes
// --dry-run; an empty or "0" value asks for nothing.
func TestBootstrapHonoursTheOldDryRunVariable(t *testing.T) {
	r := runBootstrap(t, []string{"DRY_RUN=1"}, "devmap")
	if r.code != 0 || !strings.HasSuffix(r.out, "\ninstall\ndevmap\n--dry-run\n") {
		t.Fatalf("exit %d, host saw:\n%s", r.code, r.out)
	}
	for _, off := range []string{"DRY_RUN=", "DRY_RUN=0"} {
		r := runBootstrap(t, []string{off}, "devmap")
		if r.code != 0 || strings.Contains(r.out, "--dry-run") {
			t.Fatalf("%s: exit %d, host saw:\n%s", off, r.code, r.out)
		}
	}
}
