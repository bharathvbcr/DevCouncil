package components

// The install and uninstall commands. They live here, beside the catalog
// they drive and outside the host binary, so that `cmd/dcinstall` — the
// bootstrap scripts' entry point — runs the very same code without linking
// what the host links (Gusset). `devcouncil install` and `devcouncil
// uninstall` dispatch here; there is one implementation.

import (
	"fmt"
	"path/filepath"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
)

func RunInstall(args []string) int {
	return runInstall(args, Options{})
}

// runInstall is RunInstall with the seams Options carries; tests fill them.
func runInstall(args []string, base Options) int {
	a, err := parseInstallArgs(args)
	if err != nil {
		console.Errorln(err)
		return 2
	}
	list, jsonOut, dry, names := a.list, a.jsonOut, a.dry, a.names
	if a.help {
		console.Print(HelpText)
		return 0
	}
	if a.strictConsumers && dry {
		// A rehearsal installs nothing, so there is no install for the
		// consumers to lag behind; refusing beats a verdict on nothing.
		console.Errorln("--strict-consumers judges a real install; --dry-run installs nothing")
		return 2
	}
	if list {
		prefix := Options{Prefix: a.prefix}.prefix()
		if jsonOut {
			b, err := ListJSON(prefix)
			if err != nil {
				console.Errorf("install: %v\n", err)
				return 1
			}
			if _, err := console.Println(string(b)); err != nil {
				console.Errorln(err)
				return 1
			}
			return 0
		}
		console.Print(HelpText)
		console.Println()
		for _, line := range ReceiptLines(prefix) {
			console.Println(line)
		}
		return 0
	}
	if a.rollback {
		opts := base
		opts.Prefix, opts.DryRun = a.prefix, dry
		res, err := Rollback(opts)
		if jsonOut {
			receipt := struct {
				OK              bool   `json:"ok"`
				Rollback        bool   `json:"rollback"`
				DryRun          bool   `json:"dry_run"`
				PreviousRelease string `json:"previous_release,omitempty"`
				ActiveRelease   string `json:"active_release,omitempty"`
				ActiveBinDir    string `json:"active_bin_dir,omitempty"`
				Error           string `json:"error,omitempty"`
			}{
				OK:              err == nil,
				Rollback:        true,
				DryRun:          dry,
				PreviousRelease: res.PreviousRelease,
				ActiveRelease:   res.ActiveRelease,
				ActiveBinDir:    res.ActiveBinDir,
			}
			if err != nil {
				receipt.Error = err.Error()
			}
			if jerr := console.JSON(receipt); jerr != nil {
				console.Errorln(jerr)
				return 1
			}
			if err != nil {
				return 1
			}
			return 0
		}
		if err != nil {
			console.Errorf("install --rollback: %v\n", err)
			return 1
		}
		if dry {
			console.Printf("would roll back %s from %s to %s\n", CurrentLink(opts.prefix()), res.PreviousRelease, res.ActiveRelease)
		} else {
			console.Printf("rolled back %s from %s to %s (active bin: %s)\n", CurrentLink(opts.prefix()), res.PreviousRelease, res.ActiveRelease, res.ActiveBinDir)
		}
		return 0
	}
	cs, err := Resolve(names)
	if err != nil {
		console.Errorln(err)
		return 2
	}
	opts := base
	opts.Prefix, opts.DryRun, opts.Rev = a.prefix, dry, a.rev
	if a.cleanLegacy {
		opts.CleanLegacy = true
	}
	if a.noRefresh {
		opts.NoRefresh = true
	}
	if a.src != "" {
		src, err := resolveSrc(a.src)
		if err != nil {
			console.Errorln(err)
			return 2
		}
		opts.SourceRoot = src
	}
	if IncludesHost(cs) && opts.source() == "" {
		console.Errorf("install: %v\n", opts.hostSourceError())
		return 2
	}
	if opts.Rev != "" && opts.source() != "" {
		console.Errorf("install: --rev pins a remote install, but this one builds the checkout at %s as it stands; check out that revision there instead\n", opts.source())
		return 2
	}
	if len(RustIDs(cs)) > 0 && opts.source() == "" {
		if _, err := opts.remoteRef(); err != nil {
			console.Errorf("install: %v\n", err)
			return 2
		}
	}
	var installErr error
	// A dry-run plan is already structured; do not print shell commands into JSON.
	if !jsonOut || !dry {
		installErr = Install(cs, opts)
	}
	var refresh *RefreshReport
	if !dry && installErr == nil {
		if opts.NoRefresh {
			r := RefreshReport{Skipped: true, Reason: "--no-refresh"}
			refresh = &r
		} else {
			r := runRefresh(opts.prefix(), opts)
			refresh = &r
		}
	}
	var consumers ConsumerReport
	switch {
	case dry:
		consumers = notChecked("", "dry run: nothing was installed")
	case installErr != nil:
		consumers = notChecked("", "the install failed")
	default:
		consumers = checkConsumersWithFlag(opts.source(), a.gitpulse, a.gitpulseFlag, opts)
	}
	if !jsonOut {
		if refresh != nil {
			PrintRefreshReport(*refresh)
		}
		PrintConsumerReport(consumers)
	}
	if jsonOut {
		ids := make([]string, 0, len(cs))
		for _, c := range cs {
			ids = append(ids, c.ID)
		}
		// `ok` is the receipt a caller trusts. --strict-consumers fails the
		// run when the check did not pass, so the receipt says that before
		// it is written. A non-strict install that only lags stays ok: the
		// owner installs anyway, and the exit code stays 0.
		ok := installErr == nil && !(a.strictConsumers && !consumers.Passed())
		receipt := struct {
			OK         bool            `json:"ok"`
			DryRun     bool            `json:"dry_run"`
			Components []string        `json:"components"`
			Commands   []string        `json:"commands,omitempty"`
			Error      string          `json:"error,omitempty"`
			Refresh    *RefreshReport  `json:"refresh,omitempty"`
			Consumers  *ConsumerReport `json:"consumers"`
		}{OK: ok, DryRun: dry, Components: ids, Refresh: refresh, Consumers: &consumers}
		if dry {
			receipt.Commands = PlannedCommands(cs, opts)
		}
		if installErr != nil {
			receipt.Error = installErr.Error()
		}
		if err := console.JSON(receipt); err != nil {
			console.Errorln(err)
			return 1
		}
	}
	if installErr != nil {
		console.Errorf("install: %v\n", installErr)
		return 1
	}
	// The owner installs even when a consumer lags: refusing to install
	// itself would not bring the consumer up. --strict-consumers is for
	// callers that want the lag, or an unexamined consumer, to fail the run.
	if a.strictConsumers && !consumers.Passed() {
		console.Errorln("install: --strict-consumers: the schema consumers did not all report a match (see the consumers report)")
		return 1
	}
	return 0
}

// resolveSrc makes --src absolute and requires it to be a checkout; a
// symlinked directory is accepted (the checkout test follows it).
func resolveSrc(dir string) (string, error) {
	abs, err := filepath.Abs(dir)
	if err != nil {
		return "", fmt.Errorf("--src %s: %w", dir, err)
	}
	if !looksLikeCheckout(abs) {
		return "", notACheckoutError(dir)
	}
	return abs, nil
}

// installArgs is what `devcouncil install` was asked to do.
type installArgs struct {
	list, jsonOut, dry, help bool
	prefix, src              string
	// rev pins a remote install to a commit instead of the release tag.
	rev   string
	names []string
	// gitpulse is the Waylode/GitPulse checkout whose schema-parity check runs after
	// the install; empty means WaylodeRootEnv / GitPulseRootEnv, then the sibling checkout.
	gitpulse     string
	gitpulseFlag string
	// strictConsumers fails the install when a consumer lags or was not checked.
	strictConsumers bool
	// noRefresh skips the post-install refresh of managed host assets.
	noRefresh bool
	// rollback switches <prefix>/current back to the previous verified release.
	rollback bool
	// cleanLegacy removes conflicting legacy copies outside <prefix>/current/bin.
	cleanLegacy bool
}

func parseInstallArgs(args []string) (installArgs, error) {
	var a installArgs
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-h", "--help":
			a.help = true
		case "--list":
			a.list = true
		case "--json":
			a.jsonOut = true
		case "--dry-run":
			a.dry = true
		case "--yes", "-y":
			// Confirmation is an uninstall question; the scripts this replaced
			// accepted it everywhere.
		case "--host-only":
			a.names = append(a.names, "host")
		case "--strict-consumers":
			a.strictConsumers = true
		case "--no-refresh":
			a.noRefresh = true
		case "--rollback":
			a.rollback = true
		case "--clean-legacy":
			a.cleanLegacy = true
		case "--":
			a.names = append(a.names, args[i+1:]...)
			return a, nil
		case "--prefix":
			i++
			if i >= len(args) {
				return installArgs{}, fmt.Errorf("--prefix needs a directory")
			}
			a.prefix = args[i]
		case "--src":
			i++
			if i >= len(args) || args[i] == "" {
				return installArgs{}, fmt.Errorf("--src needs a directory")
			}
			a.src = args[i]
		case "--waylode", "--gitpulse":
			flag := args[i]
			i++
			if i >= len(args) || args[i] == "" {
				return installArgs{}, fmt.Errorf("%s needs a directory", flag)
			}
			a.gitpulse = args[i]
			a.gitpulseFlag = flag
		case "--rev":
			i++
			if i >= len(args) || args[i] == "" {
				return installArgs{}, fmt.Errorf("--rev needs a commit")
			}
			a.rev = args[i]
		case "--only":
			// The bootstrap scripts' spelling of a positional name.
			i++
			if i >= len(args) || args[i] == "" {
				return installArgs{}, fmt.Errorf("--only needs a component name")
			}
			a.names = append(a.names, args[i])
		default:
			if strings.HasPrefix(args[i], "--only=") {
				only := strings.TrimPrefix(args[i], "--only=")
				if only == "" {
					return installArgs{}, fmt.Errorf("--only needs a component name")
				}
				a.names = append(a.names, only)
				continue
			}
			if strings.HasPrefix(args[i], "--prefix=") {
				a.prefix = strings.TrimPrefix(args[i], "--prefix=")
				if a.prefix == "" {
					return installArgs{}, fmt.Errorf("--prefix needs a directory")
				}
				continue
			}
			if strings.HasPrefix(args[i], "--src=") {
				a.src = strings.TrimPrefix(args[i], "--src=")
				if a.src == "" {
					return installArgs{}, fmt.Errorf("--src needs a directory")
				}
				continue
			}
			if strings.HasPrefix(args[i], "--rev=") {
				a.rev = strings.TrimPrefix(args[i], "--rev=")
				if a.rev == "" {
					return installArgs{}, fmt.Errorf("--rev needs a commit")
				}
				continue
			}
			if strings.HasPrefix(args[i], "--waylode=") || strings.HasPrefix(args[i], "--gitpulse=") {
				flag := "--gitpulse"
				if strings.HasPrefix(args[i], "--waylode=") {
					flag = "--waylode"
				}
				a.gitpulse = strings.TrimPrefix(args[i], flag+"=")
				if a.gitpulse == "" {
					return installArgs{}, fmt.Errorf("%s needs a directory", flag)
				}
				a.gitpulseFlag = flag
				continue
			}
			if strings.HasPrefix(args[i], "-") {
				return installArgs{}, fmt.Errorf("unknown flag: %s", args[i])
			}
			a.names = append(a.names, args[i])
		}
	}
	return a, nil
}

func RunUninstall(args []string) int {
	yes, dry, all, prefix, names, help := false, false, false, "", []string{}, false
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-h", "--help":
			help = true
		case "--yes", "-y":
			yes = true
		case "--dry-run":
			dry = true
		case "--all":
			all = true
		case "--prefix":
			i++
			if i >= len(args) {
				console.Errorln("--prefix needs a directory")
				return 2
			}
			prefix = args[i]
		default:
			if strings.HasPrefix(args[i], "--prefix=") {
				prefix = strings.TrimPrefix(args[i], "--prefix=")
				if prefix == "" {
					console.Errorln("--prefix needs a directory")
					return 2
				}
				continue
			}
			if strings.HasPrefix(args[i], "-") {
				console.Errorf("unknown flag: %s\n", args[i])
				return 2
			}
			names = append(names, args[i])
		}
	}
	if help {
		console.Errorln("usage: devcouncil uninstall [names…] [--all] [--yes] [--prefix DIR] [--dry-run]")
		return 0
	}
	if all && len(names) > 0 {
		console.Errorln("uninstall: do not mix --all with component names")
		return 2
	}
	if !all && len(names) == 0 {
		console.Errorln("uninstall requires a component name or --all (see --help)")
		return 2
	}
	if all {
		names = nil
	}
	cs, err := Resolve(names)
	if err != nil {
		console.Errorln(err)
		return 2
	}
	root := prefix
	if root == "" {
		root = DefaultPrefix()
	}
	if !yes && !dry {
		console.Errorf("This will remove %d component(s) from %s. Re-run with --yes.\n", len(cs), root)
		return 2
	}
	if err := Uninstall(cs, Options{Prefix: prefix, DryRun: dry, Yes: yes}); err != nil {
		console.Errorf("uninstall: %v\n", err)
		return 1
	}
	return 0
}
