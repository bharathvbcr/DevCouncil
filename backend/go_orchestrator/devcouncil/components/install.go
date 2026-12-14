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
  --prefix DIR        install root (default: $PREFIX or ~/.local)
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
default, or debug), each build is health-checked before any is installed, and
each binary is copied beside its destination and renamed into place. Outside a
checkout they come from cargo install --git, pinned to this host's release
tag (v` + version.Version + `) or to --rev; a development build, whose version
has no release tag, refuses rather than fetch the default branch. The receipt
records the source and ref of every component; --list prints them.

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
  cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag v` + version.Version + ` --locked --root ~/.local devmap-cli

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
	// SkipConverge skips post-install converge when true.
	SkipConverge bool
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
		"components": rows,
		"presets":    Presets,
		"prefix":     prefix,
	}
	st, err := LoadState(prefix)
	if err != nil {
		out["receipt_error"] = err.Error()
	} else {
		out["installed"] = st.Installed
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
	lines := []string{fmt.Sprintf("Installed under %s:", prefix)}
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
	var cmds []string
	if IncludesHost(cs) {
		if src != "" {
			out := filepath.Join(prefix, "bin", hostBinaryName())
			if runtime.GOOS != "windows" {
				cmds = append(cmds, fmt.Sprintf("bash %s  # build the Gusset engine; its CGO_* lines go to the next command",
					shellQuote(filepath.Join(src, "rust", "gusset-engine", "cgo-env.sh"))))
			}
			if runtime.GOOS == "windows" {
				cmds = append(cmds, fmt.Sprintf("go -C %s build -o <stage>\\%s ./cmd/devcouncil, then copy it beside %s and rename it into place (a running copy moves aside)",
					shellQuote(filepath.Join(src, "backend", "go_orchestrator")), hostBinaryName(), shellQuote(out)))
			} else {
				cmds = append(cmds, fmt.Sprintf("go -C %s build -o <stage>/%s ./cmd/devcouncil, ad-hoc sign on macOS, then copy it beside %s and rename it into place",
					shellQuote(filepath.Join(src, "backend", "go_orchestrator")), hostBinaryName(), shellQuote(out)))
			}
			cmds = append(cmds, fmt.Sprintf("ln -sf %s %s", hostBinaryName(), shellQuote(filepath.Join(prefix, "bin", "devc"))))
			cmds = append(cmds, fmt.Sprintf("ln -sf %s %s", hostBinaryName(), shellQuote(filepath.Join(prefix, "bin", "dev"))))
		} else {
			cmds = append(cmds, o.hostSourceError().Error())
		}
	}
	rust := RustIDs(cs)
	if len(rust) == 0 {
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
			dest := filepath.Join(prefix, "bin", rustBinaryName(c.Binary))
			cmds = append(cmds, fmt.Sprintf("health-check %s, then copy it beside %s and rename it into place",
				shellQuote(built), shellQuote(dest)))
		}
		return cmds
	}
	ref, err := o.remoteRef()
	if err != nil {
		return append(cmds, err.Error())
	}
	for _, id := range rust {
		name, args, err := cargoInstallArgs(id, "<stage>", ref)
		if err != nil {
			cmds = append(cmds, err.Error())
			continue
		}
		dest := filepath.Join(prefix, "bin", rustBinaryName(id))
		cmds = append(cmds, fmt.Sprintf("%s %s, health-check staged binary, then atomically install to %s and refresh aliases",
			name, joinQuoted(args), shellQuote(dest)))
	}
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

// Install builds and copies the selected components.
func Install(cs []Component, o Options) error {
	if o.DryRun {
		for _, c := range PlannedCommands(cs, o) {
			console.Println(c)
		}
		return nil
	}
	prefix := o.prefix()
	bindir := filepath.Join(prefix, "bin")
	if err := os.MkdirAll(bindir, 0o755); err != nil {
		return err
	}
	src := o.source()
	m, err := LoadManifest(prefix)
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

	hostVer := o.HostVersion
	if hostVer == "" {
		hostVer = version.Version
	}

	var firstErr error
	var names []string
	if IncludesHost(cs) {
		if err := installHost(src, prefix, o); err != nil {
			return err
		}
		m.RecordBinary("host", filepath.Join(bindir, hostBinaryName()), hostVer, Origin{Source: src})
		names = append(names, hostBinaryName())
	}

	if len(rust) > 0 {
		installed, err := installRust(src, prefix, rust, ref, o)
		// A checkout install that stopped part-way still put these on disk;
		// the receipt must say so or uninstall cannot find them.
		for _, id := range installed {
			m.RecordBinary(id, filepath.Join(bindir, rustBinaryName(id)), hostVer, rustFrom)
			st := m.ToLegacyState()
			st.SetDisabled(id, false)
			m.Disabled = st.Disabled
			names = append(names, rustBinaryName(id))
		}
		if err != nil {
			firstErr = err
		}
	}
	if err := SaveManifest(m); err != nil {
		if firstErr != nil {
			return fmt.Errorf("%v; also save manifest: %w", firstErr, err)
		}
		return err
	}
	for _, note := range resolutionNotes(bindir, names, o.lookPath()) {
		console.Errorln(note)
	}
	if firstErr == nil && !o.SkipConverge {
		if _, cerr := Converge(ConvergeOptions{
			Prefix:       prefix,
			Runner:       o.Runner,
			SkipProfiles: o.Runner != nil,
		}); cerr != nil {
			console.Errorf("note: post-install converge: %v\n", cerr)
		}
	}
	if firstErr == nil && IncludesHost(cs) {
		printLocalModelHint()
	}
	return firstErr
}

func installHost(src, prefix string, o Options) error {
	run := o.runner()
	bindir := filepath.Join(prefix, "bin")
	out := filepath.Join(bindir, hostBinaryName())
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
		// Always stage in a temporary directory on both Unix and Windows so a
		// failed build, codesign, or healthCheck never leaves a broken or
		// partial host binary in $PREFIX/bin.
		stage, err := os.MkdirTemp("", "devcouncil-host-")
		if err != nil {
			return fmt.Errorf("build host: %w", err)
		}
		defer os.RemoveAll(stage)
		staged := filepath.Join(stage, hostBinaryName())
		if err := run.Run("go", []string{"build", "-o", staged, "./cmd/devcouncil"}, mod, env); err != nil {
			return fmt.Errorf("build host: %w", err)
		}
		signForMacOS(staged, run)
		if o.Runner == nil || o.Prober != nil {
			if err := healthCheck("host", staged, o.prober()); err != nil {
				return fmt.Errorf("health-check host: %w", err)
			}
		}
		if err := installAtomic(staged, out); err != nil {
			return fmt.Errorf("install host: %w", err)
		}
	} else {
		return o.hostSourceError()
	}
	return installDevLink(bindir)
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

// installRust builds from the checkout when there is one, and otherwise
// installs from the public repository at ref with cargo into a staging root,
// health-checks each binary, and swaps binaries and aliases atomically.
func installRust(src, prefix string, ids []string, ref gitRef, o Options) ([]string, error) {
	if src != "" {
		return installRustFromCheckout(src, prefix, ids, o)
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
	bindir := filepath.Join(prefix, "bin")
	stagedBins := make(map[string]string, len(cs))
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
		signForMacOS(staged, run)
		if err := healthCheck(c.ID, staged, o.prober()); err != nil {
			return nil, err
		}
		console.Errorf("  %s: healthy\n", c.ID)
		stagedBins[c.ID] = staged
	}

	installed := make([]string, 0, len(cs))
	for _, c := range cs {
		dest := filepath.Join(bindir, rustBinaryName(c.Binary))
		if err := installAtomic(stagedBins[c.ID], dest); err != nil {
			return installed, fmt.Errorf("install %s: %w", c.ID, err)
		}
		for _, alias := range c.Aliases {
			if err := installComponentLink(bindir, c.Binary, alias); err != nil {
				return installed, fmt.Errorf("install %s alias %s: %w", c.ID, alias, err)
			}
		}
		console.Errorf("installed %s -> %s\n", c.ID, dest)
		installed = append(installed, c.ID)
	}
	return installed, nil
}

// Uninstall removes binaries we have a receipt for, or that live in $PREFIX/bin
// under a catalog name. It never cargo-uninstalls a foreign toolchain copy.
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
	bindir := filepath.Join(prefix, "bin")
	var errs []error
	for _, c := range cs {
		rec, have := st.Installed[c.ID]
		candidates := []string{}
		if have {
			candidates = append(candidates, rec.Binary)
		}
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
