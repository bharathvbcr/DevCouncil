package components

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/release"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const HelpText = `devcouncil install — install DevCouncil components

Usage:
  devcouncil install [names…] [options]
  devcouncil install --rollback [--prefix DIR] [--json]
  devcouncil install --list [--json]
  devcouncil uninstall [names…] [--all] [--yes] [--prefix DIR] [--dry-run]
  devcouncil disable NAME [--prefix DIR]
  devcouncil enable NAME [--prefix DIR]

Names are component IDs or presets. Empty install selects preset "all".

Presets:
  all         host + analysis (default)
  analysis    devmap dcstore dcverify dcgrep
  codeintel   devmap
  devmap      devmap only (standalone code-intelligence CLI)
  host        Go host (devcouncil + devc / dev symlinks)

Components (canonical ID and devc-* / dc-* aliases):
  host        Go orchestrator (devcouncil / devc / dev)
  devmap      code-intelligence graph (devc-map / dc-map / devmap)
  dcstore     task and lease store (devc-store / dc-store / dcstore)
  dcverify    deterministic verifier (devc-verify / dc-verify / dcverify)
  dcgrep      ignore-aware search (devc-grep / dc-grep / dcgrep)

Options:
  --only NAME         same as a positional name (repeatable)
  --list              print the catalog and what the receipt under --prefix
                      records (each component's source and ref), and exit
  --rev COMMIT        pin a remote install (no checkout) to this commit
                      instead of this host's release tag
  --json              machine-readable list/status
  --prefix DIR        managed install root (default: $PREFIX, $DEVCOUNCIL_HOME,
                      or ~/.devcouncil; active binaries at <prefix>/current/bin)
  --rollback          atomically switch <prefix>/current back to the previous
                      verified release and update the install receipt
  --clean-legacy      remove conflicting older copies detected in ~/.local/bin,
                      ~/.cargo/bin, ~/go/bin, and Waylode's app bin directory
  --src DIR           DevCouncil checkout to build from (default: $DEVCOUNCIL_ROOT,
                      then the checkout containing the working directory). The
                      host installs only from a checkout: git clone <repo>, then
                      devcouncil install --src <dir>
  --dry-run           print the commands; build, check and copy nothing
  --waylode DIR       Waylode/GitPulse checkout for the schema-consumer check
                      (default: $DEVCOUNCIL_WAYLODE_ROOT, $DEVCOUNCIL_GITPULSE_ROOT,
                       then ../Waylode or ../GitPulse)
  --gitpulse DIR      legacy alias for --waylode
  --strict-consumers  fail the install when a schema consumer is stale or
                      unverifiable, or the check could not run
  --no-refresh        skip the post-install refresh of recorded host MCP
                      configs, embedded skills, .devcouncil-agents.json, and
                      Claude plugins
  --yes               skip uninstall confirmation
  --all               uninstall every catalog component (required when no names)
  -h, --help          this help

From a checkout, Rust components are built with cargo (PROFILE=release by
default, or debug), every build is staged into a new versioned release under
~/.devcouncil/releases/<release_id>/bin and health-checked before
~/.devcouncil/current is switched atomically. A failed or interrupted install
leaves the previous ~/.devcouncil/current target untouched. Outside a checkout
they come from cargo install --git, pinned to this host's release tag
(v` + version.Version + `) or to --rev; a development build, whose version has
no release tag, refuses rather than fetch the default branch. The receipt
records the active release, previous release, source, and ref of every
component; --list prints them.

After a checkout install, the apps that read DevCouncil's schemas (GitPulse,
Manvi, Jarvis) are asked whether they carry this checkout's numbers, through
GitPulse's scripts/check-schema-parity.mjs run with node. Each lagging reader
is printed with its remedy. The install still succeeds unless
--strict-consumers is given. When GitPulse or node cannot be found, or the
check fails, times out or prints something unreadable, the report says the
consumers were NOT checked and why.

Bootstrap (no host binary yet): bash scripts/install.sh [same arguments], or
.\scripts\install.ps1 on Windows. Each builds cmd/dcinstall (this command,
without the Gusset engine the host links) into a temporary directory and runs
it. Installing the host still needs Gusset checked out beside DevCouncil. Without Go, devmap alone installs with:
  cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag v` + version.Version + ` --locked --root ~/.devcouncil/current devmap-cli
Place ~/.devcouncil/current/bin first on PATH.

There is no uv / Python install path. Components are native Go and Rust
binaries.

Examples:
  devcouncil install devmap
  devcouncil install analysis
  devcouncil install
  devcouncil uninstall dcgrep --yes
  devcouncil uninstall --all --yes
  devcouncil disable hooks          # same as: integrate uninstall --target hooks
  devcouncil disable devmap
`

// Runner is the process seam tests inject.
type Runner interface {
	Run(name string, args []string, dir string, env []string) error
}

// ExecRunner shells out. Tests replace it.
type ExecRunner struct{}

func (ExecRunner) Run(name string, args []string, dir string, env []string) error {
	ctx, cancel := context.WithTimeout(console.Context(), 15*time.Minute)
	defer cancel()
	cmd := exec.CommandContext(ctx, name, args...)
	proc.ConfigureGroup(cmd)
	cmd.Dir = dir
	cmd.Stdout = console.ChildOutput()
	cmd.Stderr = console.Stderr()
	cmd.WaitDelay = 2 * time.Second
	if len(env) > 0 {
		cmd.Env = append(os.Environ(), env...)
	}
	runErr, timedOut := proc.RunBoundedWithCleanup(ctx, cmd.Run)
	if timedOut {
		if ctx.Err() == context.Canceled {
			return fmt.Errorf("%s cancelled: %w", name, ctx.Err())
		}
		return fmt.Errorf("%s timed out after 15m", name)
	}
	return runErr
}

// Options for Install / Uninstall / Disable.
type Options struct {
	Prefix     string
	DryRun     bool
	Yes        bool
	SourceRoot string
	// Profile is the cargo profile for checkout builds: "release" or
	// "debug". Empty reads $PROFILE, then defaults to release.
	Profile string
	// Rev pins a remote (no checkout) install to this commit or ref instead
	// of the host's release tag.
	Rev string
	// HostVersion stands in for version.Version, the release whose tag a
	// remote install pins; empty means version.Version. Tests set it.
	HostVersion string
	Runner      Runner
	Prober      Prober
	// LookPath resolves a binary name on PATH for the post-install report.
	LookPath func(string) (string, error)
	// CgoEnv builds the Gusset engine in the checkout rooted at its argument
	// and returns the environment that links the host against it. Unix only;
	// nil means rust/gusset-engine/cgo-env.sh.
	CgoEnv func(src string) ([]string, error)
	// NoRefresh skips the post-install refresh of recorded host configs,
	// embedded skills, .devcouncil-agents.json, and Claude plugins.
	NoRefresh bool
	// RefreshRoot overrides the workspace directory scanned during post-install
	// refresh (default: current working directory).
	RefreshRoot string
	// RefreshHome overrides the user home directory scanned for Claude profiles
	// during post-install refresh (default: os.UserHomeDir()).
	RefreshHome string
	// RefreshFunc overrides the post-install refresh phase for tests.
	RefreshFunc func(prefix string, opts Options) RefreshReport
	// CleanLegacy removes conflicting legacy copies found in ~/.local/bin,
	// ~/.cargo/bin, ~/go/bin, and Waylode's app bin directory.
	CleanLegacy bool
	// LegacyHome overrides the home directory scanned for legacy copies
	// (default: os.UserHomeDir()). Tests set it to isolate from the host.
	LegacyHome string
}

func (o Options) runner() Runner {
	if o.Runner != nil {
		return o.Runner
	}
	return ExecRunner{}
}

func (o Options) prober() Prober {
	if o.Prober != nil {
		return o.Prober
	}
	return ExecProber{}
}

func (o Options) cgoEnv() func(string) ([]string, error) {
	if o.CgoEnv != nil {
		return o.CgoEnv
	}
	return engineCgoEnv
}

func (o Options) lookPath() func(string) (string, error) {
	if o.LookPath != nil {
		return o.LookPath
	}
	return exec.LookPath
}

func (o Options) prefix() string {
	if strings.TrimSpace(o.Prefix) != "" {
		return o.Prefix
	}
	return DefaultPrefix()
}

// notACheckoutError is the one refusal for a --src that is not a checkout.
func notACheckoutError(dir string) error {
	return fmt.Errorf("--src %s is not a DevCouncil checkout (it needs rust/devmap-cli/Cargo.toml and backend/go_orchestrator/go.mod)", dir)
}

// hostSourceError is why the host cannot be installed without a checkout.
func (o Options) hostSourceError() error {
	if o.SourceRoot != "" {
		return notACheckoutError(o.SourceRoot)
	}
	return fmt.Errorf("the host builds only from a checkout (it links the Gusset engine, so it cannot be fetched remotely): git clone %s, then devcouncil install --src <dir>", PublicGit)
}

func (o Options) source() string {
	if o.SourceRoot != "" {
		if looksLikeCheckout(o.SourceRoot) {
			return o.SourceRoot
		}
		return ""
	}
	return FindSourceRoot()
}

// ListJSON is `install --list --json`: the catalog, and the receipt under
// prefix — what is installed there and the source and ref each was built from.
// An unreadable receipt is reported in receipt_error, never as nothing
// installed.
func ListJSON(prefix string) ([]byte, error) {
	type row struct {
		Component
		PresetOf []string `json:"presets,omitempty"`
	}
	rows := make([]row, 0, len(Catalog))
	for _, c := range Catalog {
		var presets []string
		for name, ids := range Presets {
			for _, id := range ids {
				if id == c.ID {
					presets = append(presets, name)
					break
				}
			}
		}
		rows = append(rows, row{Component: c, PresetOf: presets})
	}
	out := map[string]any{
		"components":     rows,
		"presets":        Presets,
		"prefix":         prefix,
		"active_bin_dir": ActiveBinDir(prefix),
	}
	st, err := LoadState(prefix)
	if err != nil {
		out["receipt_error"] = err.Error()
	} else {
		out["installed"] = st.Installed
		if st.ActiveRelease != "" {
			out["active_release"] = st.ActiveRelease
		}
		if st.PreviousRelease != "" {
			out["previous_release"] = st.PreviousRelease
		}
	}
	return json.MarshalIndent(out, "", "  ")
}

// ReceiptLines is the human form of the receipt under prefix: one line per
// installed component with the source and ref it was built from.
func ReceiptLines(prefix string) []string {
	st, err := LoadState(prefix)
	if err != nil {
		return []string{fmt.Sprintf("Installed under %s: unknown (%v)", prefix, err)}
	}
	if len(st.Installed) == 0 {
		return []string{fmt.Sprintf("Installed under %s: nothing recorded", prefix)}
	}
	header := fmt.Sprintf("Installed under %s:", prefix)
	if st.ActiveRelease != "" {
		header = fmt.Sprintf("Installed under %s (active release %s -> %s):", prefix, st.ActiveRelease, ActiveBinDir(prefix))
	}
	lines := []string{header}
	for _, c := range Catalog {
		rec, ok := st.Installed[c.ID]
		if !ok {
			continue
		}
		from := "source not recorded (installed before receipts named it)"
		switch {
		case rec.Ref != "":
			from = rec.Source + " at " + rec.Ref
		case rec.Source != "":
			from = "checkout " + rec.Source
		}
		disabled := ""
		if st.IsDisabled(c.ID) {
			disabled = " [disabled]"
		}
		lines = append(lines, fmt.Sprintf("  %-9s %s  from %s  (%s)%s", c.ID, rec.Binary, from, rec.At, disabled))
	}
	return lines
}

// PlannedCommands is what --dry-run prints.
func PlannedCommands(cs []Component, o Options) []string {
	src := o.source()
	prefix := o.prefix()
	stageBin := filepath.Join(ReleasesDir(prefix), "<release_id>", "bin")
	var cmds []string
	if IncludesHost(cs) {
		if src != "" {
			out := filepath.Join(stageBin, hostBinaryName())
			if runtime.GOOS != "windows" {
				cmds = append(cmds, fmt.Sprintf("bash %s  # build the Gusset engine; its CGO_* lines go to the next command",
					shellQuote(filepath.Join(src, "rust", "gusset-engine", "cgo-env.sh"))))
			}
			if runtime.GOOS == "windows" {
				cmds = append(cmds, fmt.Sprintf("go -C %s build -o %s ./cmd/devcouncil",
					shellQuote(filepath.Join(src, "backend", "go_orchestrator")), shellQuote(out)))
			} else {
				cmds = append(cmds, fmt.Sprintf("go -C %s build -o %s ./cmd/devcouncil, ad-hoc sign on macOS",
					shellQuote(filepath.Join(src, "backend", "go_orchestrator")), shellQuote(out)))
			}
			cmds = append(cmds, fmt.Sprintf("ln -sf %s %s", hostBinaryName(), shellQuote(filepath.Join(stageBin, "devc"))))
			cmds = append(cmds, fmt.Sprintf("ln -sf %s %s", hostBinaryName(), shellQuote(filepath.Join(stageBin, "dev"))))
		} else {
			cmds = append(cmds, o.hostSourceError().Error())
		}
	}
	rust := RustIDs(cs)
	if len(rust) == 0 {
		if IncludesHost(cs) && src != "" {
			cmds = append(cmds, fmt.Sprintf("atomically switch %s -> releases/<release_id>", shellQuote(CurrentLink(prefix))))
		}
		return cmds
	}
	if src != "" {
		profile, err := o.profile()
		if err != nil {
			return append(cmds, err.Error())
		}
		cs, err := rustComponents(rust)
		if err != nil {
			return append(cmds, err.Error())
		}
		workspace := filepath.Join(src, "rust")
		builtDir := filepath.Join(proc.CargoTargetDir(workspace), profile)
		for _, c := range cs {
			cmds = append(cmds, fmt.Sprintf("(cd %s && cargo %s)", shellQuote(workspace), joinQuoted(cargoBuildArgs(c, profile))))
		}
		for _, c := range cs {
			built := filepath.Join(builtDir, rustBinaryName(c.Binary))
			dest := filepath.Join(stageBin, rustBinaryName(c.Binary))
			cmds = append(cmds, fmt.Sprintf("health-check %s, then stage to %s",
				shellQuote(built), shellQuote(dest)))
		}
		cmds = append(cmds, fmt.Sprintf("atomically switch %s -> releases/<release_id>", shellQuote(CurrentLink(prefix))))
		return cmds
	}
	ref, err := o.remoteRef()
	if err != nil {
		return append(cmds, err.Error())
	}
	for _, id := range rust {
		name, args, err := cargoInstallArgs(id, filepath.Join(ReleasesDir(prefix), "<release_id>"), ref)
		if err != nil {
			cmds = append(cmds, err.Error())
			continue
		}
		dest := filepath.Join(stageBin, rustBinaryName(id))
		cmds = append(cmds, fmt.Sprintf("%s %s, health-check staged binary %s and refresh aliases",
			name, joinQuoted(args), shellQuote(dest)))
	}
	cmds = append(cmds, fmt.Sprintf("atomically switch %s -> releases/<release_id>", shellQuote(CurrentLink(prefix))))
	return cmds
}

// gitRef is the commit a remote install builds: a release tag or an explicit
// revision. Kind is the cargo flag's name ("tag" or "rev").
type gitRef struct {
	Kind, Name string
}

func (r gitRef) String() string { return r.Kind + " " + r.Name }

// remoteRef is what a remote install pins to: the --rev the caller named, else
// the release tag of the version this host was built as. A host whose version
// is not a release has no tag to pin to, and fetching the default branch
// instead would install whatever was merged last — possibly at a newer store
// schema than this host and the apps that read it — so it refuses.
func (o Options) remoteRef() (gitRef, error) {
	if o.Rev != "" {
		if err := validRev(o.Rev); err != nil {
			return gitRef{}, err
		}
		return gitRef{Kind: "rev", Name: o.Rev}, nil
	}
	v := o.HostVersion
	if v == "" {
		v = version.Version
	}
	tag := "v" + v
	if _, reason := release.ParseTag(tag); reason != "" {
		return gitRef{}, fmt.Errorf("this host is a development build (version %q), so no release tag matches it and a remote install would have to fetch the default branch, which is refused: build from a checkout (git clone %s, then devcouncil install --src <dir>), or pin a commit with --rev <commit>", v, PublicGit)
	}
	return gitRef{Kind: "tag", Name: tag}, nil
}

// validRev bounds --rev to what names a git commit or ref, so the value can
// never read as another cargo flag.
func validRev(rev string) error {
	if len(rev) > 200 || strings.HasPrefix(rev, "-") {
		return fmt.Errorf("--rev %q is not a commit or ref name", rev)
	}
	for _, r := range rev {
		ok := r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' || strings.ContainsRune("._/-", r)
		if !ok {
			return fmt.Errorf("--rev %q is not a commit or ref name", rev)
		}
	}
	return nil
}

func cargoInstallArgs(id, prefix string, ref gitRef) (string, []string, error) {
	if ref.Kind != "tag" && ref.Kind != "rev" || ref.Name == "" {
		return "", nil, fmt.Errorf("remote install of %s has no pinned ref", id)
	}
	args := []string{"install", "--git", PublicGit, "--" + ref.Kind, ref.Name, "--locked", "--force", "--root", prefix}
	switch id {
	case "devmap":
		args = append(args, "devmap-cli")
	case "dcstore":
		args = append(args, "--bin", "dcstore", "dc-store")
	case "dcverify":
		args = append(args, "--bin", "dcverify", "dc-verify")
	case "dcgrep":
		args = append(args, "--bin", "dcgrep", "dc-grep")
	case "dcredact":
		args = append(args, "--bin", "dcredact", "dc-redact-cli")
	default:
		return "", nil, fmt.Errorf("no remote install command for %s", id)
	}
	return "cargo", args, nil
}

func shellQuote(s string) string {
	if s == "" {
		return "''"
	}
	if !strings.ContainsAny(s, " \t\n'\"\\$`") {
		return s
	}
	return "'" + strings.ReplaceAll(s, "'", `'\''`) + "'"
}

func joinQuoted(args []string) string {
	parts := make([]string, len(args))
	for i, a := range args {
		parts[i] = shellQuote(a)
	}
	return strings.Join(parts, " ")
}

func hostBinaryName() string {
	if runtime.GOOS == "windows" {
		return "devcouncil.exe"
	}
	return "devcouncil"
}

func rustBinaryName(id string) string {
	if runtime.GOOS == "windows" {
		return id + ".exe"
	}
	return id
}

// Install stages all selected components into a new versioned release directory
// (<prefix>/releases/<release_id>/bin), health-checks every built binary, and
// atomically switches <prefix>/current only after all checks pass.
func Install(cs []Component, o Options) error {
	if o.DryRun {
		for _, c := range PlannedCommands(cs, o) {
			console.Println(c)
		}
		return nil
	}
	prefix := o.prefix()
	if err := os.MkdirAll(prefix, 0o755); err != nil {
		return err
	}
	src := o.source()
	st, err := LoadState(prefix)
	if err != nil {
		return err
	}
	rust := RustIDs(cs)
	// Resolved before anything is built, so a host that cannot pin a remote
	// install refuses with nothing changed.
	rustFrom := Origin{Source: src}
	var ref gitRef
	if len(rust) > 0 && src == "" {
		if ref, err = o.remoteRef(); err != nil {
			return err
		}
		rustFrom = Origin{Source: PublicGit, Ref: ref.String()}
	}
	if IncludesHost(cs) && src == "" {
		return o.hostSourceError()
	}

	prevRelease := st.ActiveRelease
	if prevRelease == "" {
		prevRelease = CurrentReleaseID(prefix)
	}
	releaseID := NewReleaseID()
	stageBinDir, err := StageRelease(prefix, releaseID)
	if err != nil {
		return err
	}
	activated := false
	defer func() {
		if !activated {
			_ = os.RemoveAll(ReleaseDir(prefix, releaseID))
		}
	}()

	var names []string
	if IncludesHost(cs) {
		if err := stageHost(src, stageBinDir, o); err != nil {
			return err
		}
		names = append(names, hostBinaryName())
	}

	var stagedRust []string
	if len(rust) > 0 {
		stagedRust, err = stageRust(src, prefix, stageBinDir, rust, ref, o)
		if err != nil {
			return err
		}
		for _, id := range stagedRust {
			names = append(names, rustBinaryName(id))
		}
	}

	if err := ActivateRelease(prefix, releaseID); err != nil {
		return err
	}
	activated = true

	activeBinDir := ActiveBinDir(prefix)
	if prevRelease != "" && prevRelease != releaseID {
		st.PreviousRelease = prevRelease
	}
	st.ActiveRelease = releaseID
	st.ReleaseHistory = recordReleaseHistory(st.ReleaseHistory, releaseID)

	if IncludesHost(cs) {
		st.Record("host", filepath.Join(activeBinDir, hostBinaryName()), Origin{Source: src})
	}
	for _, id := range stagedRust {
		st.Record(id, filepath.Join(activeBinDir, rustBinaryName(id)), rustFrom)
		st.SetDisabled(id, false)
	}
	if err := SaveState(st); err != nil {
		return err
	}

	if pruned, err := PruneReleases(prefix, defaultRetainedReleases, st.ActiveRelease, st.PreviousRelease); err != nil {
		console.Errorf("note: could not prune old releases: %v\n", err)
	} else if len(pruned) > 0 {
		console.Errorf("pruned %d older release(s) under %s\n", len(pruned), ReleasesDir(prefix))
	}

	console.Errorf("activated release %s -> %s\n", releaseID, activeBinDir)
	for _, note := range resolutionNotes(activeBinDir, names, o.lookPath()) {
		console.Errorln(note)
	}
	legacy := DetectLegacyBinaries(activeBinDir, names, o.LegacyHome)
	if len(legacy) > 0 {
		if o.CleanLegacy {
			removed, cerr := CleanLegacyBinaries(legacy, false)
			for _, p := range removed {
				console.Errorf("removed legacy binary %s\n", p)
			}
			if cerr != nil {
				console.Errorf("warning: %v\n", cerr)
			}
		} else {
			console.Errorf("note: detected %d legacy binary copy/copies outside %s:\n", len(legacy), activeBinDir)
			for _, c := range legacy {
				console.Errorf("  - %s\n", c.Path)
			}
			console.Errorf("  Put %s first on PATH, or re-run with --clean-legacy to remove legacy copies.\n", activeBinDir)
		}
	}
	if IncludesHost(cs) {
		printLocalModelHint()
	}
	return nil
}

// RollbackResult describes an atomic rollback to a prior verified release.
type RollbackResult struct {
	PreviousRelease string `json:"previous_release"`
	ActiveRelease   string `json:"active_release"`
	ActiveBinDir    string `json:"active_bin_dir"`
}

// Rollback atomically switches <prefix>/current back to the previous verified
// release and updates the install receipt.
func Rollback(o Options) (RollbackResult, error) {
	prefix := o.prefix()
	st, err := LoadState(prefix)
	if err != nil {
		return RollbackResult{}, err
	}
	active := st.ActiveRelease
	if active == "" {
		active = CurrentReleaseID(prefix)
	}

	candidates := []string{}
	if st.PreviousRelease != "" {
		candidates = append(candidates, st.PreviousRelease)
	}
	candidates = append(candidates, st.ReleaseHistory...)
	if diskReleases, err := ListReleases(prefix); err == nil {
		candidates = append(candidates, diskReleases...)
	}

	var target string
	for _, cand := range unique(candidates) {
		if cand == "" || cand == active {
			continue
		}
		if info, err := os.Stat(ReleaseBinDir(prefix, cand)); err == nil && info.IsDir() {
			target = cand
			break
		}
	}
	if target == "" {
		return RollbackResult{}, fmt.Errorf("no previous verified release available to roll back to under %s", ReleasesDir(prefix))
	}
	if o.DryRun {
		return RollbackResult{
			PreviousRelease: active,
			ActiveRelease:   target,
			ActiveBinDir:    ActiveBinDir(prefix),
		}, nil
	}
	if err := ActivateRelease(prefix, target); err != nil {
		return RollbackResult{}, err
	}
	st.PreviousRelease = active
	st.ActiveRelease = target
	st.ReleaseHistory = recordReleaseHistory(st.ReleaseHistory, target)
	if err := SaveState(st); err != nil {
		return RollbackResult{}, err
	}
	return RollbackResult{
		PreviousRelease: active,
		ActiveRelease:   target,
		ActiveBinDir:    ActiveBinDir(prefix),
	}, nil
}

func stageHost(src, stageBinDir string, o Options) error {
	run := o.runner()
	out := filepath.Join(stageBinDir, hostBinaryName())
	if src != "" {
		mod := filepath.Join(src, "backend", "go_orchestrator")
		// On Unix the host links the Gusset engine. A plain go build fails at
		// link on a fresh clone, and after an engine rebuild relinks the old
		// archive from Go's cache; cgo-env.sh builds the engine and keys the
		// cgo flags on the archive's hash. Its own message says what is
		// missing when the Gusset checkout is not beside DevCouncil.
		var env []string
		if runtime.GOOS != "windows" {
			var err error
			if env, err = o.cgoEnv()(src); err != nil {
				return fmt.Errorf("build host: %w", err)
			}
		}
		stage, err := os.MkdirTemp("", "devcouncil-host-")
		if err != nil {
			return fmt.Errorf("build host: %w", err)
		}
		defer os.RemoveAll(stage)
		build := filepath.Join(stage, hostBinaryName())
		if err := run.Run("go", []string{"build", "-o", build, "./cmd/devcouncil"}, mod, env); err != nil {
			return fmt.Errorf("build host: %w", err)
		}
		signForMacOS(build, run)
		if err := installAtomic(build, out); err != nil {
			return fmt.Errorf("install host: %w", err)
		}
	} else {
		return o.hostSourceError()
	}
	return installDevLink(stageBinDir)
}

func installDevLink(bindir string) error {
	for _, alias := range []string{"devc", "dev"} {
		if err := installComponentLink(bindir, "devcouncil", alias); err != nil {
			return err
		}
	}
	return nil
}

func installComponentLink(bindir, targetBin, alias string) error {
	if runtime.GOOS == "windows" {
		src := filepath.Join(bindir, targetBin+".exe")
		dest := filepath.Join(bindir, alias+".exe")
		if err := installAtomic(src, dest); err != nil {
			return fmt.Errorf("install %s.exe: %w", alias, err)
		}
		return nil
	}
	dest := filepath.Join(bindir, alias)
	kind, err := classifyComponentLink(dest, targetBin)
	if err != nil {
		return err
	}
	if kind == devLinkOurs {
		if err := os.Remove(dest); err != nil {
			return err
		}
	}
	return os.Symlink(targetBin, dest)
}

type devLinkKind int

const (
	devLinkAbsent devLinkKind = iota
	devLinkOurs
	devLinkForeign
)

func classifyDevLink(dest string) (devLinkKind, error) {
	return classifyComponentLink(dest, "devcouncil")
}

func classifyComponentLink(dest, targetBin string) (devLinkKind, error) {
	info, err := os.Lstat(dest)
	if err != nil {
		if os.IsNotExist(err) {
			return devLinkAbsent, nil
		}
		return 0, err
	}
	if info.IsDir() && info.Mode()&os.ModeSymlink == 0 {
		return devLinkForeign, fmt.Errorf("refusing to replace %s (it is a directory)", dest)
	}
	if info.Mode()&os.ModeSymlink != 0 {
		target, err := os.Readlink(dest)
		if err != nil {
			return 0, err
		}
		base := filepath.Base(target)
		if base != targetBin && base != targetBin+".exe" {
			return devLinkForeign, fmt.Errorf("refusing to replace %s (symlink to %s, not %s)", dest, target, targetBin)
		}
		return devLinkOurs, nil
	}
	return devLinkForeign, fmt.Errorf("refusing to replace %s (not a symlink to our binary)", dest)
}

// stageRust builds from the checkout when there is one, and otherwise
// installs from the public repository at ref with cargo, staging verified
// binaries into stageBinDir before the active release pointer is switched.
func stageRust(src, prefix, stageBinDir string, ids []string, ref gitRef, o Options) ([]string, error) {
	if src != "" {
		return stageRustFromCheckout(src, stageBinDir, ids, o)
	}
	cs, err := rustComponents(ids)
	if err != nil {
		return nil, err
	}
	if err := os.MkdirAll(prefix, 0o755); err != nil {
		return nil, err
	}
	stageRoot, err := os.MkdirTemp(prefix, ".devcouncil-remote-stage-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(stageRoot)

	run := o.runner()
	for _, c := range cs {
		name, args, err := cargoInstallArgs(c.ID, stageRoot, ref)
		if err != nil {
			return nil, err
		}
		if err := run.Run(name, args, "", nil); err != nil {
			return nil, fmt.Errorf("%s: %w", c.ID, err)
		}
		staged := filepath.Join(stageRoot, "bin", rustBinaryName(c.Binary))
		if _, err := os.Stat(staged); err != nil {
			return nil, fmt.Errorf("expected staged %s after remote install: %w", staged, err)
		}
		if err := healthCheck(c.ID, staged, o.prober()); err != nil {
			return nil, err
		}
		console.Errorf("  %s: healthy\n", c.ID)
	}

	stagedIDs := make([]string, 0, len(cs))
	for _, c := range cs {
		staged := filepath.Join(stageRoot, "bin", rustBinaryName(c.Binary))
		dest := filepath.Join(stageBinDir, rustBinaryName(c.Binary))
		if err := installAtomic(staged, dest); err != nil {
			return stagedIDs, fmt.Errorf("install %s: %w", c.ID, err)
		}
		for _, alias := range c.Aliases {
			if err := installComponentLink(stageBinDir, c.Binary, alias); err != nil {
				return stagedIDs, fmt.Errorf("install %s alias %s: %w", c.ID, alias, err)
			}
		}
		console.Errorf("staged %s -> %s\n", c.ID, dest)
		stagedIDs = append(stagedIDs, c.ID)
	}
	return stagedIDs, nil
}

// Uninstall removes binaries we have a receipt for, or that live in
// $PREFIX/current/bin or legacy $PREFIX/bin under a catalog name. It never
// cargo-uninstalls a foreign toolchain copy.
//
// A component that cannot be removed does not stop the others. Each one
// removed is forgotten and the receipt saved before the next, so the receipt
// never lists a binary that is gone; one that failed, even in part, stays
// listed so a re-run finds what is left. The error names every failure.
func Uninstall(cs []Component, o Options) error {
	prefix := o.prefix()
	st, err := LoadState(prefix)
	if err != nil {
		return err
	}
	bindirs := []string{ActiveBinDir(prefix), filepath.Join(prefix, "bin")}
	var errs []error
	for _, c := range cs {
		rec, have := st.Installed[c.ID]
		candidates := []string{}
		if have {
			candidates = append(candidates, rec.Binary)
		}
		for _, bindir := range bindirs {
			candidates = append(candidates, filepath.Join(bindir, rustBinaryName(c.Binary)))
			if c.ID == "host" {
				candidates = append(candidates, filepath.Join(bindir, hostBinaryName()))
				if runtime.GOOS == "windows" {
					for _, alias := range c.Aliases {
						candidates = append(candidates, filepath.Join(bindir, alias+".exe"))
					}
				}
			} else if runtime.GOOS == "windows" {
				for _, alias := range c.Aliases {
					candidates = append(candidates, filepath.Join(bindir, alias+".exe"))
				}
			}
		}
		removed, failed := false, false
		for _, p := range unique(candidates) {
			did, err := removeOwned(prefix, p, o.DryRun)
			if err != nil {
				errs = append(errs, fmt.Errorf("%s: %w", c.ID, err))
				failed = true
				continue
			}
			if did {
				removed = true
			}
		}
		if runtime.GOOS != "windows" {
			for _, bindir := range bindirs {
				for _, alias := range c.Aliases {
					linkPath := filepath.Join(bindir, alias)
					kind, err := classifyComponentLink(linkPath, c.Binary)
					if err != nil {
						console.Errorf("note: left %s in place: %v\n", linkPath, err)
					} else if kind == devLinkOurs {
						if _, err := removeOwned(prefix, linkPath, o.DryRun); err != nil {
							errs = append(errs, fmt.Errorf("%s: %w", c.ID, err))
							failed = true
						}
					}
				}
			}
		}
		if failed || !(removed || have) {
			continue
		}
		st.Forget(c.ID)
		if o.DryRun {
			continue
		}
		if err := SaveState(st); err != nil {
			// Removing more would widen the gap between disk and receipt.
			errs = append(errs, fmt.Errorf("removed %s but could not save the receipt (it still lists %s; re-run uninstall): %w", c.ID, c.ID, err))
			return errors.Join(errs...)
		}
	}
	return errors.Join(errs...)
}

func pathInside(prefix, candidate string) bool {
	if candidate == "" || prefix == "" {
		return false
	}
	root := filepath.Clean(prefix)
	target := filepath.Clean(candidate)
	if filepath.VolumeName(root) != filepath.VolumeName(target) {
		return false
	}
	rel, err := filepath.Rel(root, target)
	if err != nil {
		return false
	}
	if rel == "." || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		return false
	}
	return true
}

func removeOwned(prefix, path string, dry bool) (bool, error) {
	if !pathInside(prefix, path) {
		return false, nil
	}
	info, err := os.Lstat(path)
	if err != nil {
		if os.IsNotExist(err) {
			return false, nil
		}
		return false, err
	}
	if info.IsDir() {
		console.Errorf("note: left directory %s in place\n", path)
		return false, nil
	}
	if dry {
		console.Println("rm", path)
		return true, nil
	}
	// os.Remove's error already reads "remove <path>: <reason>".
	if err := os.Remove(path); err != nil && !os.IsNotExist(err) {
		return false, err
	}
	return true, nil
}

func unique(in []string) []string {
	seen := map[string]bool{}
	var out []string
	for _, s := range in {
		if s == "" || seen[s] {
			continue
		}
		seen[s] = true
		out = append(out, s)
	}
	return out
}

// Disable keeps binaries on disk and records them as skipped.
func catalogID(id string) (string, error) {
	id = strings.TrimSpace(strings.ToLower(id))
	if id == "" {
		return "", fmt.Errorf("unknown component %q", id)
	}
	c, ok := Lookup(id)
	if !ok {
		return "", fmt.Errorf("unknown component %q", id)
	}
	return c.ID, nil
}

func Disable(id string, o Options) error {
	id, err := catalogID(id)
	if err != nil {
		return err
	}
	if o.DryRun {
		console.Println("disable", id)
		return nil
	}
	st, err := LoadState(o.prefix())
	if err != nil {
		return err
	}
	st.SetDisabled(id, true)
	return SaveState(st)
}

// Enable clears a disable mark.
func Enable(id string, o Options) error {
	id, err := catalogID(id)
	if err != nil {
		return err
	}
	if o.DryRun {
		console.Println("enable", id)
		return nil
	}
	st, err := LoadState(o.prefix())
	if err != nil {
		return err
	}
	st.SetDisabled(id, false)
	return SaveState(st)
}
