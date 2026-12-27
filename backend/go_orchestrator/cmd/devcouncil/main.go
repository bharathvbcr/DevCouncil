// Command devcouncil is the DevCouncil host binary: MCP server, integrate, skills.
package main

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/components"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/integrate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/mcp"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/durablelog"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/gate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

func main() {
	os.Exit(runCLI(os.Args[1:]))
}

const ProtocolVersion = 1

func versionJSON() string {
	return fmt.Sprintf(`{"ok":true,"id":"host","component":"devcouncil","version":%q,"build_id":%q,"protocol_version":%d}`, Version, version.BuildID(), ProtocolVersion)
}

func isVersionArg(arg string) bool {
	return arg == "version" || arg == "--version" || arg == "-V" || arg == "-v"
}

func dispatch(args []string) int {
	if len(args) < 1 {
		usage()
		return 2
	}
	if args[0] == "--json" && len(args) > 1 && isVersionArg(args[1]) {
		if _, err := console.Println(versionJSON()); err != nil {
			console.Errorf("version: %v\n", err)
			return 1
		}
		return 0
	}
	run, ok := commands[args[0]]
	if !ok {
		console.Errorf("unknown command: %s\n", args[0])
		usage()
		return 2
	}
	return run(args[1:])
}

// commands is the dispatch table: every top-level command this binary runs,
// keyed by the name a caller types after `dev` or `devcouncil`.
//
// It is data rather than a switch so that the things which name commands to
// agents — the policy allowlist, its denial text and the packaged skills — can
// be held to it by a test. Each of those once named `dev status`,
// `dev checkout` or `dev doctor`, which exit 2 here; a name that is not a key
// in this table is a name no agent can run.
var commands = map[string]func(args []string) int{
	"mcp":          runMCP,
	"mcp-server":   runMCP,
	"integrate":    runIntegrate,
	"integrations": runIntegrate,
	"skills":       runSkills,
	"verify":       runVerify,
	"pr-gate":      runPRGate,
	"tool":         runTool,
	"grep":         runGrep,
	"search":       runSearch,
	"install":      components.RunInstall,
	"uninstall":    components.RunUninstall,
	"disable":      runDisable,
	"enable":       runEnable,
	"gate":         runGate,
	"task":         runTask,
	"review":       runReview,
	"doctor":       runDoctor,
	"hook":         runHook,
	"logs":         runLogs,
	"spec":         runSpec,
	"workflow":     runWorkflow,
	"map":          func(args []string) int { return runDevmap(mapArgs(args)) },
	"devmap":       func(args []string) int { return runDevmap(mapArgs(args)) },
	"graph":        func(args []string) int { return runDevmap(mapArgs(args)) },
	"ast":          func(args []string) int { return runDevmap(astArgs(args)) },
	"gusset-check": func([]string) int { return runGussetCheck() },
	"version":      runVersion,
	"--version":    runVersion,
	"-V":           runVersion,
	"-v":           runVersion,
	"help":         runHelp,
	"-h":           runHelp,
	"--help":       runHelp,
}

func runVersion(args []string) int {
	for _, arg := range args {
		if arg == "--json" {
			console.Println(versionJSON())
			return 0
		}
	}
	console.Println("devcouncil " + Version + " (build " + version.BuildID() + ")")
	return 0
}

func runHelp([]string) int {
	usage()
	return 0
}

func usage() {
	console.Errorf(`devcouncil — DevCouncil host binary (Phase 7)

The same binary is installed as ` + "`devc`" + `, ` + "`dev`" + `, and ` + "`devcouncil`" + `.

Usage:
  devcouncil mcp [--project-root DIR]
                                   Run the MCP stdio server (tools also accept per-call repo_path/root)
  devcouncil install [names…] [--list] [--json] [--prefix DIR] [--dry-run] [--rev COMMIT]
  devcouncil uninstall [names…] [--yes] [--prefix DIR]
  devcouncil disable NAME [--prefix DIR]
  devcouncil enable NAME [--prefix DIR]
  devcouncil gate status [--json] [--project-root DIR]
  devcouncil gate set --mode off|advisory|enforce
  devcouncil task create --id ID --title TITLE [--description TEXT] [--status S] [--priority 1-3]
                              [--scope-json JSON | --scope-file PATH] [--project-root DIR]
  devcouncil task status ID --to backlog|ready|in_progress|review|done [--project-root DIR]
  devcouncil task show ID [--json] [--project-root DIR]
                                   Tasks are workbench items; these wrap ` + "`dcstore work`" + `
  devcouncil review subject [--json] [--project-root DIR]
  devcouncil review record --file RECORD.json [--json] [--project-root DIR]
  devcouncil review list --task ID [--criterion AC] [--json] [--project-root DIR]
                                   Independent reviews that prove llm_review criteria; record is the
                                   harness's (refused in agent shells)
  devcouncil review waive-stub --path P --reason R [--task ID] --sign-key KEY.json [--json] [--project-root DIR]
                                   Sign a waiver for one declared stub (allow-stub); a person's command,
                                   refused in agent shells
  devcouncil doctor [--json] [--mcp] [--project-root DIR]
                                   Which store next_task reads, and how many ready items it holds;
                                   --mcp also starts each MCP server and times its handshake and tools/list
  devcouncil tool list [--json]
  devcouncil tool call NAME [--args JSON|-] [--project-root DIR]
                                   The devcouncil_* MCP tools from a shell, same registry and answer text;
                                   the fallback when an MCP call errors or times out
  devcouncil hook <event>     Retired lifecycle compatibility (silent no-op)
  devcouncil hook status|disable [--project-root DIR] [--client HOST]
  devcouncil integrate HOST [--apply|--check|--dry-run] [--retire-duplicates] [--project-root DIR] [--devmap-bin PATH]
                         [--devmap-command PATH]
                                   default --check: exits 1 if a file differs or is missing, 3 if devmap refused;
                                   --devmap-command is the absolute devmap path written into host entries
  devcouncil integrate HOST --remove [--apply|--check|--dry-run]
                                   take back what the last --apply registered, following its receipt
                                   (.devcouncil-integrate-HOST.json); default --check
  devcouncil integrations …        Alias of integrate
  devcouncil integrate uninstall --target hooks [--dry-run] [--project-root DIR]
  devcouncil skills list
  devcouncil skills scaffold [--skill NAME] [--project-root DIR] [--dry-run] [--check]
                                   --check writes nothing and exits 1 if any file is missing or differs
  devcouncil verify TASK_ID [--json] [--mode off|advisory|enforce] [--sandbox local|readonly] [--coverage PATH]
                    [--evidence-contract PATH --evidence-bundle PATH --evidence-artifacts-root DIR
                     --expected-contract-sha256 HEX --expected-capability-sha256 HEX
                     --expected-run-id ID --expected-session-id ID --expected-epoch N]
                                   The evidence flags go together: each automated acceptance criterion
                                   must then be proved by the bundle as well as by the commands passing
  devcouncil pr-gate --base SHA [--head SHA] [--repo DIR] [--mode enforce|advisory|off]
                                   Deterministic static PR verification gate (JSON, Markdown, SARIF, annotations)
  devcouncil grep PATTERN [--json] [--path DIR] [--max N] [--ignore-case]
                                   Search via the ` + "`dcgrep`" + ` client (missing binary is an error, never an empty match list)
  devcouncil search QUERY [--type symbol|structural|literal|regex] [--path DIR] [--max N] [--json]
                                   Unified search routing across ` + "`devmap`" + ` (symbol/structural) and ` + "`dcgrep`" + ` (literal/regex)
  devcouncil map [devmap args…]   Exec ` + "`devc-map`" + ` / ` + "`devmap`" + ` (bare invocation: build --manifest; aliases: devmap, graph)
  devcouncil ast …                Exec ` + "`devmap ast`" + `
  devcouncil spec init|validate|export-tasks [args…]
                                   Specification hierarchy, validation, and task export
  devcouncil workflow run|status|resume [args…]
                                   Declarative DAG workflow execution engine
  devcouncil logs [--path] [--tail N] [--hook] [--json]
                                   Where the mcp and hook modes keep their durable log (7 days, 64 MiB);
                                   DEVCOUNCIL_LOG_DIR, DEVCOUNCIL_FILE_LOG=0, DEVCOUNCIL_LOG_LEVEL=debug
  devcouncil gusset-check         Prove the linked Rust engine is dc-glob on Gusset

Presentation: --progress auto|always|never (default: auto). JSON stays on stdout.
NO_COLOR removes color; TERM=dumb and non-UTF-8 locales use simpler output.

First-time (no host yet): bash scripts/install.sh [install args…] builds this
host into a temporary directory and runs ` + "`devcouncil install`" + ` with the same
arguments. Standalone devmap without Go:
  cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag v` + Version + ` --locked devmap-cli

Hosts: the ones ` + "`devmap integrate --help`" + ` lists; DevMap owns the host table.
`)
}

// projectRoot is the repository a command acts on when no --project-root was
// given: DEVCOUNCIL_PROJECT_ROOT, else the working directory.
//
// Both are checked by checkProjectRoot. The environment value used to be
// returned verbatim, and a host that wrote `"${CLAUDE_PROJECT_DIR}"` into an
// MCP config without expanding it handed this binary a relative path whose
// first component is a literal `${CLAUDE_PROJECT_DIR}` — so state was created
// under a directory of that name beside wherever the host happened to start.
// A root that is wrong is refused before anything is read or written under it.
func projectRoot() (string, error) {
	if v, set := os.LookupEnv("DEVCOUNCIL_PROJECT_ROOT"); set {
		return checkProjectRoot(v, "DEVCOUNCIL_PROJECT_ROOT")
	}
	wd, err := os.Getwd()
	if err != nil {
		return "", fmt.Errorf("cannot resolve the project root: the working directory is unreadable (%v); pass --project-root DIR", err)
	}
	return checkProjectRoot(wd, "the working directory")
}

// resolveRoot is the root after flag parsing: the --project-root value when one
// was given (already checked by checkProjectRoot), otherwise projectRoot().
func resolveRoot(fromFlag string) (string, error) {
	if fromFlag != "" {
		return fromFlag, nil
	}
	return projectRoot()
}

// checkProjectRoot refuses a project root that cannot be the repository the
// caller meant, and returns it cleaned. source names where the value came from
// so the refusal says what to fix.
//
// Refused: empty; containing `$` (an unexpanded variable — DevMap refuses the
// same class in rust/devmap-serve/src/root_resolve.rs); relative (it would
// resolve against whatever directory the host launched from); missing; not a
// directory. Nothing is created to make a root valid.
func checkProjectRoot(dir, source string) (string, error) {
	if strings.TrimSpace(dir) == "" {
		return "", fmt.Errorf("%s is empty; it must name the repository directory", source)
	}
	if strings.Contains(dir, "$") {
		return "", fmt.Errorf("%s is %q, which contains an unexpanded shell variable: "+
			"the host that launched this command did not substitute it. Configure the host "+
			"with the absolute repository path", source, dir)
	}
	if !filepath.IsAbs(dir) {
		return "", fmt.Errorf("%s is %q, which is relative; it must be an absolute path to the repository", source, dir)
	}
	info, err := os.Stat(dir)
	if err != nil {
		return "", fmt.Errorf("%s is %q, which cannot be used: %w", source, dir, err)
	}
	if !info.IsDir() {
		return "", fmt.Errorf("%s is %q, which is not a directory", source, dir)
	}
	return filepath.Clean(dir), nil
}

// projectRootFlag reads the value after a --project-root at args[i], checks it,
// and reports it on stderr when it is refused. ok is false for a missing or
// refused value; the caller exits 2.
func projectRootFlag(args []string, i int) (root string, ok bool) {
	if i >= len(args) {
		console.Errorln("--project-root needs a directory")
		return "", false
	}
	root, err := checkProjectRoot(args[i], "--project-root")
	if err != nil {
		console.Errorln(err)
		return "", false
	}
	return root, true
}

// mcpHelp counts the tools rather than naming a number, so serving another one
// cannot leave the help text behind.
func mcpHelp() string {
	return fmt.Sprintf(mcpHelpFormat, len(devcouncil.ServedToolNames()))
}

const mcpHelpFormat = `devcouncil mcp — run the DevCouncil MCP stdio server

Usage:
  devcouncil mcp [--project-root DIR]

Options:
  --project-root DIR   Default repository root when tool calls omit repo_path/root
                       (defaults to DEVCOUNCIL_PROJECT_ROOT or current working directory)
  -h, --help           Print this help message and exit

All %d devcouncil_* MCP tools also accept an optional repo_path (alias: root)
argument so a single global server can serve multiple repositories.
`

// runMCP runs the MCP stdio server with its durable log: stderr is discarded by
// the hosts that launch it, so every diagnostic written through console.Stderr
// is mirrored into the log, and the session is bracketed by start and end
// markers. Help and usage errors that precede the server are logged too, since
// a misconfigured host entry is exactly what the log is for.
func runMCP(args []string) int {
	for _, a := range args {
		if a == "-h" || a == "--help" || a == "help" {
			return runMCPServe(args, nil)
		}
	}
	lg := openDurableLog("mcp")
	restore := console.MirrorStderr(lg.StderrWriter("stderr"))
	lg.Slog().Info("starting", "args", strings.Join(args, " "))
	code := runMCPServe(args, lg)
	restore()
	closeDurableLog(lg, code)
	return code
}

func runMCPServe(args []string, lg *durablelog.Logger) int {
	rootFlag := ""
	sawServe := false
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-h", "--help", "help":
			console.Error(mcpHelp())
			return 0
		case "--project-root":
			i++
			r, ok := projectRootFlag(args, i)
			if !ok {
				return 2
			}
			rootFlag = r
		case "serve":
			if sawServe {
				console.Errorf("devcouncil mcp: unexpected argument: %s\n", args[i])
				console.Error(mcpHelp())
				return 2
			}
			sawServe = true
			console.Errorln(`devcouncil mcp: "serve" subcommand is deprecated; invoke "devcouncil mcp" directly`)
		default:
			console.Errorf("devcouncil mcp: unknown argument: %s\n", args[i])
			console.Error(mcpHelp())
			return 2
		}
	}
	root, err := resolveRoot(rootFlag)
	if err != nil {
		console.Errorf("devcouncil mcp: %v\n", err)
		return 2
	}
	// Served without a gate rather than not at all when it cannot be built: the
	// task loop and the verifier do not depend on it, and
	// devcouncil_policy_check_write answers not_initialized instead of a
	// verdict it could not reach. The gate is rebuilt whenever config.yaml
	// changes, so a corrected file recovers on this same server.
	st := openStore(root)
	if st != nil {
		defer st.Close()
	}
	reg := newMCPRegistry(root, st, console.Stderr())
	reg.OpenStore = func() *store.Client { return openStore(root) }
	pool := newMCPRegistryPool(console.Stderr(), "devcouncil mcp")
	defer pool.Close()
	reg.ResolveRepo = pool.Get

	srv := &mcp.Server{Registry: reg, ResolveRegistry: pool.Get, Err: console.Stderr()}
	if lg != nil {
		lg.Slog().Info("serving", "root", root)
	}
	if err := srv.Serve(); err != nil {
		console.Errorf("devcouncil mcp: %v\n", err)
		return 1
	}
	return 0
}

func newMCPRegistryPool(w io.Writer, who string) *devcouncil.RegistryPool {
	return devcouncil.NewRegistryPool(16, func(repoRoot string) (*devcouncil.Registry, error) {
		r := devcouncil.NewRegistry(repoRoot, openStore(repoRoot), nil)
		r.OpenStore = func() *store.Client { return openStore(repoRoot) }
		r.OpenGate = func() (*gate.Gate, error) { return openAnnouncedGate(repoRoot, w, who) }
		return r, nil
	})
}

// openStore returns the task-store client, or nil when the project has no
// state database or no dcstore it may run.
//
// The database is the `workbench.db` config key, repo-local by construction
// (gatescfg.ResolveWorkbenchDB refuses anything outside .devcouncil/): the host
// never opens GitPulse's profile database. A key that cannot be honoured is
// said out loud and yields no store, never a silent read of the default one.
//
// The binary is resolved here, to a path, and never left as the bare name:
// exec would search PATH for a bare name again, with none of the checks that
// keep a dcstore inside the repository from owning its task store. A
// database without a binary is said out loud, because the callers report a
// nil client as state that is unavailable, which alone would be false.
func openStore(root string) *store.Client {
	loc, err := gatescfg.ResolveWorkbenchDB(root)
	if err != nil {
		console.Errorf("devcouncil: the task store cannot be opened: %v\n", err)
		return nil
	}
	if _, err := os.Stat(loc.Path); err != nil {
		return nil
	}
	return dcstoreClient(root, loc.Path)
}

// dcstoreClient is the client for a database that exists, or nil with the
// reason said.
func dcstoreClient(root, db string) *store.Client {
	bin, err := proc.ResolveComponent("dcstore", root, proc.Override{})
	if err != nil {
		remedy := "install it with `devcouncil install dcstore`"
		if errors.Is(err, proc.ErrRepositoryLocal) {
			remedy = "put a folder with a dcstore from outside the repository first on PATH " +
				"(`devcouncil install dcstore` puts one in ~/.local/bin)"
		}
		console.Errorf("devcouncil: %s exists but no dcstore can run against it: %v; %s\n", db, err, remedy)
		return nil
	}
	return store.New(bin, db)
}

// openGate builds the write gate the MCP policy tool consults, with the
// repository's DevMap subsystem map behind its subsystem-neighbour rung.
//
// The map is the code graph plus the subsystems repo_map.json declares, both
// read from DevMap's resolved state directory (repomap.LoadForRoot).
//
// Every way the map can be less than whole is said on stderr and none of them
// allows a write the whole map would refuse. No graph, or one that cannot be
// read, leaves the map nil: the policy layer records `repo_map.unavailable` on
// each decision it would have consulted and falls back to same-directory, which
// is narrower than the neighbour relation, never wider. A manifest that is
// missing, unreadable or stale is left out, and the rung then judges by the
// graph's single-directory areas, exactly as if the file did not exist.
func openGate(root string) (*gate.Gate, error) {
	regFlags, err := flags.NewHarnessRegistry(filepath.Join(root, ".devcouncil", "config.yaml"))
	if err != nil {
		return nil, err
	}
	m := loadGateMap(root)
	// Assigned through the nil check, as Manvi's buildGate does: a nil
	// *repomap.Map stored in the policy.SubsystemMap interface is a non-nil
	// interface, and the policy layer would consult a map that answers nothing
	// instead of recording that it has none.
	var subsystems policy.SubsystemMap
	if m != nil {
		if areas := m.Areas(); len(areas) > 0 {
			subsystems = m
		}
	}
	// The gate's Matcher stays nil: fnmatch decides every pattern question
	// (docs/gusset-candidates.md).
	return gate.New(regFlags, root, subsystems)
}

// gateMapTimeout is how long opening a gate waits for DevMap to say whether the
// map is current. A variable so tests over a real devmap can allow for a machine
// that is slow to start one.
var gateMapTimeout = repomap.StatusTimeout

// loadGateMap loads the map a gate at root judges by, or nil when there is no
// usable code graph, and prints what is missing from it.
func loadGateMap(root string) *repomap.Map {
	const noMap = "the write gate's subsystem-neighbour rung is unavailable and unplanned writes fall back to same-directory scope"
	var m *repomap.Map
	var err error
	// The manifest, and the two files that say whether to believe it.
	decides := []string{repomap.RepoMapPath(root), repomap.ArtifactStampPath(root), repomap.StorePath(root)}
	if i := slices.IndexFunc(decides, func(p string) bool { return agentMayWrite(root, p) }); i >= 0 {
		m, err = repomap.LoadIfPresent(repomap.CodeGraphPath(root))
		if _, statErr := os.Lstat(decides[i]); statErr == nil || m != nil {
			console.Errorf("devcouncil: %s is not a protected path, so the agent this gate judges could edit it to widen "+
				"its own scope; no declared subsystem was applied. Keep DevMap's state in .devmap or .devcouncil, "+
				"or outside the repository and the temp directories.\n", decides[i])
		}
	} else {
		// console.Context ends on a signal wherever the command handles signals
		// itself; the MCP host at startup does not, and a signal ends it outright.
		ctx, cancel := context.WithTimeout(console.Context(), gateMapTimeout)
		defer cancel()
		m, err = repomap.LoadForRootContext(ctx, root, func(devmap string) error {
			if agentMayWrite(root, devmap) {
				return fmt.Errorf("the agent this gate judges could write the devmap that would be asked, %s; "+
					"put one outside the repository and the temp directories first on PATH, or name it in DEVMAP_BIN", devmap)
			}
			return nil
		})
	}
	switch {
	case errors.Is(err, repomap.ErrNotBuilt):
		console.Errorf("devcouncil: %v; %s. Write both with `devmap build --manifest`.\n", err, noMap)
		return nil
	case err != nil:
		console.Errorf("devcouncil: repo map %s is unreadable (%v); %s. Rebuild it with `devmap build --manifest`.\n",
			repomap.CodeGraphPath(root), err, noMap)
		return nil
	case m == nil:
		return nil
	}
	for _, line := range m.Degraded() {
		console.Errorf("devcouncil: the write gate's repo map is degraded: %s\n", line)
	}
	return m
}

// agentMayWrite reports whether some task could authorise a write to path. It
// asks the write ladder itself, with no task: a path no task can reach is
// refused before the ladder looks for one, and every other path is refused only
// for having none, or is a temp file and allowed. DEVMAP_HOME can put the state
// directory in either of the last two places.
func agentMayWrite(root, path string) bool {
	d := policy.FileGate{Root: root, HardRules: true}.EvaluateFileChange(path, nil, dc.OpModify, false)
	return !d.Blocked() || d.Rule == policy.RuleNoTask
}

// newMCPRegistry is the registry runMCP serves: its write gate follows
// config.yaml, and is built here, once, so the weakened-flag line and any
// refusal are on w at startup rather than at the first policy_check_write.
func newMCPRegistry(root string, st *store.Client, w io.Writer) *devcouncil.Registry {
	reg := devcouncil.NewRegistry(root, st, nil)
	reg.OpenGate = func() (*gate.Gate, error) { return openAnnouncedGate(root, w, "devcouncil mcp") }
	_, _ = reg.CurrentGate()
	return reg
}

// openAnnouncedGate is openGate plus the operator-facing record of how it went:
// a gate that cannot be built is said, and so is every Safety flag that is not
// at its safest value (gate.Report's WeakenedFlags — the dev posture, an env or
// user-level override), so a weakening is visible on stderr rather than only in
// a report the MCP host never prints. It runs on every build, including a
// rebuild after config.yaml changed. who prefixes each line.
func openAnnouncedGate(root string, w io.Writer, who string) (*gate.Gate, error) {
	g, err := openGate(root)
	if err != nil {
		_, _ = fmt.Fprintf(w, "%s: write gate unavailable: %v\n", who, err)
		return nil, err
	}
	if m, ok := g.Subsystems.(*repomap.Map); ok && m != nil {
		if areas := m.Areas(); len(areas) > 0 {
			_, _ = fmt.Fprintf(w, "%s: loaded DevMap subsystem map (%d area(s))\n", who, len(areas))
		}
	}
	if weak := g.Report().WeakenedFlags; len(weak) > 0 {
		_, _ = fmt.Fprintf(w, "%s: write gate running with weakened safety flags: %s\n", who, strings.Join(weak, "; "))
	}
	return g, nil
}

func astArgs(rest []string) []string {
	out := make([]string, 0, 1+len(rest))
	out = append(out, "ast")
	return append(out, rest...)
}

// Kernel globals that clap accepts on either side of the subcommand. Value
// flags must be consumed here so `dev map --root /tmp` is not treated as a
// subcommand named `/tmp`.
var devmapBoolFlags = map[string]struct{}{
	"--json": {}, "--verbose": {}, "-v": {},
	"--help": {}, "-h": {}, "--version": {}, "-V": {},
	"--no-freshness-walk": {}, "--no-daemon": {},
}

var devmapValueFlags = map[string]struct{}{
	"--db": {}, "-d": {}, "--root": {}, "--progress": {}, "--max-json-bytes": {},
}

func mapArgs(rest []string) []string {
	globals, tail, ok := peelDevmapGlobals(rest)
	if !ok {
		return rest
	}
	if helpOrVersion(globals) && !subcommandToken(tail) {
		return rest
	}
	if len(tail) == 0 {
		return concat(globals, "build", "--manifest")
	}
	if isFlagToken(tail[0]) {
		return concat(concat(globals, "build", "--manifest"), tail...)
	}
	return rest
}

func peelDevmapGlobals(args []string) (globals, rest []string, ok bool) {
	i := 0
	for i < len(args) {
		a := args[i]
		if a == "--" {
			return args[:i], args[i+1:], true
		}
		if name, val, eq := equalsFlag(a); eq {
			if _, isBool := devmapBoolFlags[name]; isBool {
				i++
				continue
			}
			if _, isVal := devmapValueFlags[name]; isVal {
				if val == "" {
					return nil, nil, false
				}
				i++
				continue
			}
			return args[:i], args[i:], true
		}
		if _, isBool := devmapBoolFlags[a]; isBool {
			i++
			continue
		}
		if _, isVal := devmapValueFlags[a]; isVal {
			if i+1 >= len(args) || isFlagToken(args[i+1]) {
				return nil, nil, false
			}
			i += 2
			continue
		}
		return args[:i], args[i:], true
	}
	return args, nil, true
}

func equalsFlag(a string) (name, val string, ok bool) {
	if !strings.HasPrefix(a, "--") {
		return "", "", false
	}
	i := strings.IndexByte(a, '=')
	if i < 0 {
		return "", "", false
	}
	return a[:i], a[i+1:], true
}

func isFlagToken(a string) bool {
	return strings.HasPrefix(a, "-") && a != "-"
}

func subcommandToken(tail []string) bool {
	for _, a := range tail {
		if !isFlagToken(a) && a != "--" {
			return true
		}
	}
	return false
}

func helpOrVersion(args []string) bool {
	for _, a := range args {
		name := a
		if i := strings.IndexByte(a, '='); i >= 0 {
			name = a[:i]
		}
		switch name {
		case "--help", "-h", "--version", "-V", "-v":
			return true
		}
	}
	return false
}

func concat(head []string, extra ...string) []string {
	out := make([]string, 0, len(head)+len(extra))
	out = append(out, head...)
	return append(out, extra...)
}

// A full `devmap build --manifest` can take minutes on a large tree; this is
// a hang bound, not a performance budget.
const devmapPassthroughTimeout = 10 * time.Minute

// importsIndex reports whether a devmap command line puts an index made elsewhere
// in the place of a repository's own, from an archive, a relay or another checkout,
// or on the relay, from which a daemon that this host did not start pulls it.
//
// `dev map *` is allowed to an agent with no lease (policy.NoTaskAllowedCommands),
// and the write gate decides by the index which unplanned files that agent may
// write. DevMap vouches for an imported index by the hashes stored in it, so one
// made elsewhere, with the hashes of these files and couplings of the maker's
// choosing, would be believed.
func importsIndex(args []string) bool {
	for _, a := range args {
		if a == "--seed-from" || strings.HasPrefix(a, "--seed-from=") {
			return true
		}
	}
	_, tail, ok := peelDevmapGlobals(args)
	if !ok {
		tail = args
	} else if len(tail) == 0 {
		return false
	}
	if ok && !isFlagToken(tail[0]) {
		return tail[0] == "seed" || tail[0] == "cache" && slices.ContainsFunc(tail, movesArchive)
	}
	// What is left starts with something this host cannot read.
	return slices.Contains(tail, "seed") || slices.ContainsFunc(tail, movesArchive)
}

// movesArchive reports whether word is a `devmap cache` command importsIndex means.
func movesArchive(word string) bool { return word == "unpack" || word == "pull" || word == "push" }

// devmapEnv is the environment devmap gets from this command. DevMap's daemon, which
// `serve` is and other commands can start, pulls an index from the relay by itself
// when it finds a relay token, so only `cache` gets the token, whose `status` reports
// on it, and `cache` starts no daemon.
func devmapEnv(args, environ []string) []string {
	if _, tail, ok := peelDevmapGlobals(args); ok && len(tail) > 0 && tail[0] == "cache" {
		return append(slices.Clip(environ), "DEVMAP_AUTOSPAWN=0")
	}
	return slices.DeleteFunc(slices.Clone(environ), func(entry string) bool {
		name, _, _ := strings.Cut(entry, "=")
		return strings.EqualFold(name, "GITPULSE_RELAY_TOKEN")
	})
}

func runDevmap(args []string) int {
	if importsIndex(args) {
		console.Errorln("devcouncil: an index from an archive, a relay or another checkout is not imported through this command, nor one pushed to a relay, because " +
			"agents may run it without a task and the write gate decides by the index what they may write; run `devmap cache unpack`, " +
			"`devmap cache pull`, `devmap cache push`, `devmap seed` or `devmap build --seed-from` itself")
		return 2
	}
	bin, err := resolveDevmap(devmapRoot(args))
	if err != nil {
		console.Errorln(err)
		return 1
	}
	parent, stop := signal.NotifyContext(console.Context(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	ctx, cancel := context.WithTimeout(parent, devmapPassthroughTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, bin, args...)
	proc.ConfigureGroup(cmd)
	cmd.Env = devmapEnv(args, os.Environ())
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	cmd.WaitDelay = 2 * time.Second
	runErr, timedOut := proc.RunBoundedWithCleanup(ctx, cmd.Run)
	if timedOut {
		if ctx.Err() == context.Canceled {
			console.Errorln("DevMap command cancelled")
			return 130
		}
		console.Errorf("devmap did not return within %s\n", devmapPassthroughTimeout)
		return 1
	}
	if runErr != nil {
		if ee, ok := runErr.(*exec.ExitError); ok {
			return ee.ExitCode()
		}
		console.Errorf("devcouncil: %v\n", runErr)
		return 1
	}
	return 0
}

// devmapRoot is the repository a `dev map` invocation is about: the value of
// devmap's own --root flag, else "" for the working directory, which is what
// devmap analyzes without one. Arguments after `--` are not flags.
func devmapRoot(args []string) string {
	for i := 0; i < len(args); i++ {
		a := args[i]
		if a == "--" {
			break
		}
		if name, val, eq := equalsFlag(a); eq && name == "--root" {
			return val
		}
		if a == "--root" && i+1 < len(args) {
			return args[i+1]
		}
	}
	return ""
}

// resolveDevmap honours DEVMAP_BIN when set: used or refused, never replaced
// by a PATH lookup. An empty value is unset. A devmap inside root — the
// repository the invocation analyzes — is refused.
func resolveDevmap(root string) (string, error) {
	found, err := proc.ResolveComponent("devmap", root, proc.EnvOverride("DEVMAP_BIN"))
	if errors.Is(err, exec.ErrNotFound) {
		return "", fmt.Errorf("devmap binary not found on PATH or ~/.local/bin; build rust/ and install the `devmap` binary")
	}
	return found, err
}

func runIntegrate(args []string) int {
	if len(args) < 1 {
		// `devmap integrate` owns the host list, and its own refusal of an
		// unknown name prints it.
		console.Errorln("integrate requires a host; `devmap integrate --help` lists them")
		return 2
	}
	if args[0] == "uninstall" {
		return runIntegrateUninstall(args[1:])
	}
	if args[0] == "--help" || args[0] == "-h" {
		usage()
		return 0
	}
	opts := integrate.Options{Host: args[0], Mode: integrate.ModeCheck}
	remove := false
	modeSet := false
	setMode := func(mode integrate.Mode) bool {
		if modeSet && opts.Mode != mode {
			console.Errorf("conflicting modes: --%s and --%s; pass one\n", opts.Mode, mode)
			return false
		}
		opts.Mode, modeSet = mode, true
		return true
	}
	for i := 1; i < len(args); i++ {
		switch args[i] {
		case "--help", "-h":
			usage()
			return 0
		case "--remove":
			remove = true
		case "--apply":
			if !setMode(integrate.ModeApply) {
				return 2
			}
		case "--check":
			if !setMode(integrate.ModeCheck) {
				return 2
			}
		case "--dry-run":
			if !setMode(integrate.ModeDryRun) {
				return 2
			}
		case "--retire-duplicates":
			opts.RetireDuplicates = true
		case "--write-gate":
			// Retired, not merely unsupported. Answered by name rather than
			// left to "unknown flag" because it appears in existing scripts
			// and release notes, and the reason it went away is the part a
			// caller needs: nothing here ever gated a write.
			console.Errorln("--write-gate was removed: DevCouncil lifecycle hooks are " +
				"retired, so no host hook can gate a write. Nothing enforced it before " +
				"this flag was removed either — it was refused. Use the devcouncil_* MCP " +
				"policy tools and verification explicitly.")
			return 2
		case "--project-root":
			i++
			root, ok := projectRootFlag(args, i)
			if !ok {
				return 2
			}
			opts.Root = root
		case "--devmap-bin":
			i++
			if i >= len(args) {
				console.Errorln("--devmap-bin needs a path")
				return 2
			}
			opts.DevmapBin = args[i]
		case "--devmap-command":
			i++
			if i >= len(args) || strings.TrimSpace(args[i]) == "" {
				console.Errorln("--devmap-command needs a path")
				return 2
			}
			if !filepath.IsAbs(args[i]) {
				console.Errorf("--devmap-command %q is relative; it must be an absolute path\n", args[i])
				return 2
			}
			opts.DevmapCommand = args[i]
		case "--json":
			// always print receipt JSON on stdout for scripting
		default:
			console.Errorf("unknown flag: %s\n", args[i])
			return 2
		}
	}
	root, err := resolveRoot(opts.Root)
	if err != nil {
		console.Errorf("integrate: %v\n", err)
		return 2
	}
	opts.Root = root
	self, _ := os.Executable()
	opts.SelfBin = self
	if remove {
		if opts.DevmapCommand != "" {
			// --remove only cuts entries by name; it writes none, so the
			// command would be ignored, and an ignored flag reads as obeyed.
			console.Errorln("--devmap-command names the command an apply writes; --remove writes no entry")
			return 2
		}
		if opts.RetireDuplicates {
			console.Errorln("--retire-duplicates cannot be combined with --remove")
			return 2
		}
		return runIntegrateRemove(opts)
	}
	receipt, err := integrate.Run(opts)
	if err != nil {
		console.Errorf("integrate: %v\n", err)
		// A partial failure still carries what was written before it stopped,
		// and that receipt is the only record of it. A refusal carries no
		// receipt at all, and emitting `null` there reads as a result.
		if receipt != nil {
			if writeErr := console.JSON(receipt); writeErr != nil {
				console.Errorln(writeErr)
			}
		}
		// DevMap reporting that it could not do the work is not drift: a
		// script gating on --check must be able to tell "differs" (1) from
		// "could not be checked" (3).
		var reported *devmap.Reported
		if errors.As(err, &reported) {
			return exitDevmapRefused
		}
		return 1
	}
	if err := console.JSON(receipt); err != nil {
		console.Errorln(err)
		return 1
	}
	if opts.Mode == integrate.ModeApply {
		console.Errorf("%s integration configured (host hooks retired).\n", opts.Host)
	}
	if opts.Mode == integrate.ModeCheck {
		if drifted := receipt.Drifted(); len(drifted) > 0 {
			console.Errorf("integrate --check: %d file(s) differ from the expected installation: %s\n",
				len(drifted), strings.Join(drifted, ", "))
			return 1
		}
	}
	return 0
}

// runIntegrateRemove undoes an apply from its receipt. Like every mutating
// integrate mode it defaults to --check; `--remove --apply` writes. A check
// exits 1 while anything is still registered.
func runIntegrateRemove(opts integrate.Options) int {
	receipt, err := integrate.Remove(integrate.RemoveOptions{
		Root: opts.Root, Host: opts.Host, Mode: opts.Mode, DevmapBin: opts.DevmapBin, SelfBin: opts.SelfBin,
	})
	if receipt != nil {
		if writeErr := console.JSON(receipt); writeErr != nil {
			console.Errorln(writeErr)
			return 1
		}
	}
	if err != nil {
		console.Errorf("integrate --remove: %v\n", err)
		var reported *devmap.Reported
		if errors.As(err, &reported) {
			return exitDevmapRefused
		}
		return 1
	}
	if opts.Mode == integrate.ModeCheck {
		if present := receipt.Present(); len(present) > 0 {
			console.Errorf("integrate --remove --check: still registered in: %s\n", strings.Join(present, ", "))
			return 1
		}
	}
	return 0
}

// Exit codes of `integrate --check`: 0 installed, 1 a file differs or is
// missing, 2 usage, 3 DevMap reported an error and the tree was not checked.
const exitDevmapRefused = 3

// runIntegrateUninstall removes host wiring. `--target hooks` is what
// `dev hook disable` calls: DevCouncil lifecycle hooks are retired, and this is
// the one command that takes their registrations back off a host.
func runIntegrateUninstall(args []string) int {
	opts := integrate.UninstallOptions{Target: integrate.TargetHooks, Mode: integrate.ModeApply}
	modeSet := false
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--apply", "--dry-run", "--check":
			mode := integrate.Mode(strings.TrimPrefix(args[i], "--"))
			if modeSet && opts.Mode != mode {
				console.Errorln("conflicting cleanup modes")
				return 2
			}
			opts.Mode = mode
			modeSet = true
		case "--target", "--project-root", "--client":
			flag := args[i]
			i++
			if i >= len(args) || args[i] == "" || strings.HasPrefix(args[i], "--") {
				console.Errorf("%s needs a value\n", flag)
				return 2
			}
			switch flag {
			case "--target":
				opts.Target = integrate.Target(args[i])
			case "--project-root":
				root, ok := projectRootFlag(args, i)
				if !ok {
					return 2
				}
				opts.Root = root
			case "--client":
				opts.Client = args[i]
			}
		case "--json":
		case "--help", "-h":
			return printHookHelp()
		default:
			console.Errorf("unknown cleanup flag: %s\n", args[i])
			return 2
		}
	}
	root, err := resolveRoot(opts.Root)
	if err != nil {
		console.Errorf("integrate uninstall: %v\n", err)
		return 2
	}
	opts.Root = root
	receipt, err := integrate.Uninstall(opts)
	if receipt != nil {
		if writeErr := console.JSON(receipt); writeErr != nil {
			console.Errorf("receipt: %v\n", writeErr)
			return 1
		}
	}
	if err != nil {
		console.Errorf("integrate uninstall: %v\n", err)
		return 1
	}
	if opts.Mode == integrate.ModeCheck && len(receipt.HookEntries) > 0 {
		return 1
	}
	return 0
}

func runSkills(args []string) int {
	if len(args) < 1 {
		console.Errorln("usage: devcouncil skills list|scaffold ...")
		return 2
	}
	switch args[0] {
	case "list":
		return runSkillsList(args[1:])
	case "scaffold":
		return runSkillsScaffold(args[1:])
	default:
		console.Errorf("unknown skills subcommand: %s\n", args[0])
		console.Errorln("usage: devcouncil skills list|scaffold ...")
		return 2
	}
}

func runSkillsList(args []string) int {
	jsonOut := false
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--json":
			jsonOut = true
		default:
			console.Errorf("unknown flag: %s\n", args[i])
			return 2
		}
	}
	all, err := skills.Embedded.Load()
	if err != nil {
		console.Errorf("skills: %v\n", err)
		return 1
	}
	if jsonOut {
		names := make([]string, 0, len(all))
		for _, s := range all {
			names = append(names, s.Name)
		}
		if err := console.JSON(map[string]any{"skills": names, "total": len(names)}); err != nil {
			console.Errorln(err)
			return 1
		}
		return 0
	}
	for _, s := range all {
		console.Println(s.Name)
	}
	return 0
}

func runSkillsScaffold(args []string) int {
	root := ""
	dryRun := false
	checkOnly := false
	var filter []string
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--dry-run":
			dryRun = true
		case "--check":
			checkOnly = true
		case "--project-root":
			i++
			r, ok := projectRootFlag(args, i)
			if !ok {
				return 2
			}
			root = r
		case "--skill":
			i++
			if i >= len(args) {
				return 2
			}
			filter = append(filter, args[i])
		default:
			console.Errorf("unknown flag: %s\n", args[i])
			return 2
		}
	}
	root, err := resolveRoot(root)
	if err != nil {
		console.Errorf("skills scaffold: %v\n", err)
		return 2
	}
	all, err := skills.Embedded.Load()
	if err != nil {
		console.Errorf("skills: %v\n", err)
		return 1
	}
	selected := all
	if len(filter) > 0 {
		have := map[string]skills.Skill{}
		for _, s := range all {
			have[s.Name] = s
		}
		// Every requested name must exist. Installing the subset that happened
		// to match and exiting 0 reports a typo as a completed install.
		selected = nil
		seen := map[string]struct{}{}
		for _, name := range filter {
			s, ok := have[name]
			if !ok {
				console.Errorf("Unknown skill: %s\n", name)
				return 1
			}
			if _, repeat := seen[name]; repeat {
				continue
			}
			seen[name] = struct{}{}
			selected = append(selected, s)
		}
	}
	result, err := skills.Scaffold(skills.Options{
		Root: root, Skills: selected, DryRun: dryRun, CheckOnly: checkOnly,
	})
	if err != nil {
		console.Errorf("skills scaffold: %v\n", err)
		return 1
	}
	if dryRun || checkOnly {
		if err := console.JSON(result); err != nil {
			console.Errorln(err)
			return 1
		}
		// --check answers a question, so it must be able to say no: a tree that
		// still needs files exits non-zero, an installed one exits 0.
		if checkOnly && len(result.Files) > 0 {
			return 1
		}
		return 0
	}
	console.Printf("Wrote %d skill file(s):\n", len(result.Files))
	for _, f := range result.Files {
		console.Printf("  %s\n", f)
	}
	return 0
}

// verifyEvidenceFlagNames are verify's evidence flags. They are given together
// or not at all.
var verifyEvidenceFlagNames = []string{
	"--evidence-contract", "--evidence-bundle", "--evidence-artifacts-root",
	"--expected-contract-sha256", "--expected-capability-sha256",
	"--expected-run-id", "--expected-session-id", "--expected-epoch",
}

// verifyEvidenceFlags holds the evidence flags verify was given, by name.
type verifyEvidenceFlags map[string]string

func (f verifyEvidenceFlags) known(name string) bool {
	return slices.Contains(verifyEvidenceFlagNames, name)
}

func (f *verifyEvidenceFlags) set(name, value string) {
	if *f == nil {
		*f = verifyEvidenceFlags{}
	}
	(*f)[name] = value
}

// bundle is the bundle the flags name, nil when none was given. A partial set
// is an error: run without the bundle, it would report a proof other than the
// one asked for.
func (f verifyEvidenceFlags) bundle() (*verify.EvidenceBundle, error) {
	if len(f) == 0 {
		return nil, nil
	}
	var missing []string
	for _, name := range verifyEvidenceFlagNames {
		if strings.TrimSpace(f[name]) == "" {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		return nil, fmt.Errorf("an evidence bundle also needs %s", strings.Join(missing, ", "))
	}
	epoch, err := strconv.ParseUint(f["--expected-epoch"], 10, 64)
	if err != nil || epoch == 0 {
		return nil, fmt.Errorf("--expected-epoch must be a positive integer (got %q)", f["--expected-epoch"])
	}
	return &verify.EvidenceBundle{
		ContractPath:             f["--evidence-contract"],
		BundlePath:               f["--evidence-bundle"],
		ArtifactsRoot:            f["--evidence-artifacts-root"],
		ExpectedContractSHA256:   f["--expected-contract-sha256"],
		ExpectedCapabilitySHA256: f["--expected-capability-sha256"],
		ExpectedRunID:            f["--expected-run-id"],
		ExpectedSessionID:        f["--expected-session-id"],
		ExpectedEpoch:            epoch,
	}, nil
}

func runVerify(args []string) int {
	root := ""
	jsonOut := false
	sandbox := verify.SandboxLocal
	taskID := ""
	modeFlag := ""
	coveragePath := ""
	var evidence verifyEvidenceFlags
	for i := 0; i < len(args); i++ {
		if evidence.known(args[i]) {
			// A value that looks like a flag is the next flag: taking it would
			// swallow it and hand dcverify an option where it expects a value.
			if i+1 >= len(args) || strings.HasPrefix(args[i+1], "-") {
				console.Errorf("%s needs a value\n", args[i])
				return 2
			}
			evidence.set(args[i], args[i+1])
			i++
			continue
		}
		switch args[i] {
		case "--json":
			jsonOut = true
		case "--coverage":
			i++
			if i >= len(args) {
				console.Errorln("--coverage needs a path to a coverage profile")
				return 2
			}
			coveragePath = args[i]
		case "--sandbox":
			i++
			if i >= len(args) {
				console.Errorln("--sandbox needs a value")
				return 2
			}
			parsed, err := verify.ParseSandbox(args[i])
			if err != nil {
				console.Errorln(err)
				return 2
			}
			sandbox = parsed
		case "--mode":
			i++
			if i >= len(args) {
				console.Errorln("--mode needs off, advisory, or enforce")
				return 2
			}
			modeFlag = args[i]
		case "--project-root":
			i++
			r, ok := projectRootFlag(args, i)
			if !ok {
				return 2
			}
			root = r
		case "-h", "--help":
			console.Errorln("usage: devcouncil verify TASK_ID [--json] [--mode off|advisory|enforce] " +
				"[--sandbox local|readonly] [--coverage PATH] " +
				"[--evidence-contract PATH --evidence-bundle PATH --evidence-artifacts-root DIR " +
				"--expected-contract-sha256 HEX --expected-capability-sha256 HEX " +
				"--expected-run-id ID --expected-session-id ID --expected-epoch N]")
			return 0
		default:
			if strings.HasPrefix(args[i], "-") {
				console.Errorf("unknown flag: %s\n", args[i])
				return 2
			}
			if taskID == "" {
				taskID = args[i]
			} else {
				console.Errorf("unexpected argument: %s\n", args[i])
				return 2
			}
		}
	}
	if taskID == "" {
		console.Errorln("verify requires TASK_ID")
		return 2
	}
	bundle, err := evidence.bundle()
	if err != nil {
		console.Errorf("verify: %v\n", err)
		return 2
	}
	root, err = resolveRoot(root)
	if err != nil {
		console.Errorf("verify: %v\n", err)
		return 2
	}
	// No write gate: verification reads the store and the lease, and building
	// the gate would load the whole code graph for a run that never asks it a
	// question.
	reg := devcouncil.NewRegistry(root, openStore(root), nil)
	gate := reg.GateState()
	if modeFlag != "" {
		parsed, err := gatescfg.ParseMode(modeFlag)
		if err != nil {
			console.Errorln(err)
			return 2
		}
		gate = verify.GateState{Mode: parsed, Origin: "flag"}
	}
	return verify.RunCLIWithOptions(console.Context(), root, reg.Store, taskID, gate, sandbox, coveragePath, jsonOut,
		verify.VerifyOptions{Evidence: bundle})
}
