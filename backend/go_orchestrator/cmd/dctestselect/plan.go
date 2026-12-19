package main

import (
	"encoding/json"
	"fmt"
	"path"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

const planSchema = 1

// Widening records why the selection is wider than the blast's own test list.
// Each one is logged as it is made: a selection that grew for a reason nobody
// can read back is indistinguishable from one that grew by accident.
type Widening struct {
	Scope  string `json:"scope"`
	Reason string `json:"reason"`
}

// Unit is what a command covers, in the terms a failure is reported in: a
// crate (every target cargo test -p runs), a Go package, a TypeScript package,
// a Python project root, or a Swift package.
//
// Audit decides whether a failed test was inside the selection by matching its
// package against these, so the unit is the same shape cargo prints in its
// `to rerun pass` line, not a path this program invented.
type Unit struct {
	Kind string `json:"kind"` // "rust", "go", "typescript", "python", or "swift"
	// Pkg is a cargo package name, a Go import path, a TypeScript package name,
	// a Python root directory, or a Swift package name.
	Pkg string `json:"pkg"`
	// Runs are the crate's test targets that cargo runs with no feature switched
	// on. libtest prints a section for each, headed by its source and binary
	// name, so a crate whose log shows none of them ran nothing. Empty for Go,
	// and for a crate with no such target (every target `test = false` or gated
	// by a feature), which cannot be asked for a section and is not checked.
	Runs []UnitRun `json:"runs,omitempty"`
}

// UnitRun is a test target as cargo's `Running` header spells it: the source
// path relative to the package (cargo prints it that way, so two crates both
// print `src/lib.rs`) and the crate name its binary is named for, which tells
// them apart.
type UnitRun struct {
	Src  string `json:"src"`
	Name string `json:"name"`
}

// Selected is one command of the fast phase.
type Selected struct {
	Command
	Units []Unit `json:"units"`
	// Files are the blast's test paths this command was built from. Empty for
	// a widened command, whose Why says what it was built from instead.
	Files []string `json:"files"`
	// Seeds are the blast seeds that sit in this command's own package. A test
	// reached through the graph from a seed in another package has none here;
	// the blast gives no per-test attribution, so none is invented.
	Seeds []string `json:"seeds"`
	Why   string   `json:"why"`
}

// Dropped is a blast test path that no command of this job's full suite runs.
type Dropped struct {
	Path   string `json:"path"`
	Reason string `json:"reason"`
}

// BlastUnattributedSummary is the part of a BlastUnattributed entry kept in
// BlastSummary so scopeCmd can independently verify change_unattributed.
type BlastUnattributedSummary struct {
	Path   string `json:"path"`
	Reason string `json:"reason"`
	Status string `json:"status,omitempty"`
}

// BlastSummary is the part of the blast worth keeping in an artifact.
type BlastSummary struct {
	Change       string                     `json:"change"`
	Complete     bool                       `json:"complete"`
	Unavailable  []json.RawMessage          `json:"unavailable"`
	Unattributed []BlastUnattributedSummary `json:"unattributed"`
	SeedsTotal   int                        `json:"seeds_total"`
	Seeds        []string                   `json:"seeds"`
	TestsTotal   int                        `json:"tests_total"`
}

// Plan is the selector's whole decision.
type Plan struct {
	Schema  int           `json:"schema"`
	Base    string        `json:"base"`
	Head    string        `json:"head"`
	Trigger string        `json:"trigger"`
	Blast   *BlastSummary `json:"blast"`
	// Everything means the selection is the full suite, so the fast phase is
	// skipped and nothing can be outside the selection. It is also the plan for
	// a selection that names every package of a suite's universe: that command
	// would be the full suite's own, run twice.
	Everything   bool       `json:"everything"`
	DeferredFull []string   `json:"deferred_full,omitempty"`
	Widened      []Widening `json:"widened"`
	Selected     []Selected `json:"selected"`
	Dropped      []Dropped  `json:"dropped"`
	Full         []Command  `json:"full"`
	Notices      []string   `json:"notices"`
}

// normalize turns every list a plan decoded as JSON null into an empty one. The
// strict decode accepts `"widened": null`, so a hand-edited or foreign plan
// reaches the consumers with nil lists; the artifact would then carry null where
// its schema says a list. Every plan is read through loadPlan, so this is the
// one place that makes them all the same shape.
func (p *Plan) normalize() {
	if p.Blast != nil {
		if p.Blast.Unavailable == nil {
			p.Blast.Unavailable = []json.RawMessage{}
		}
		if p.Blast.Unattributed == nil {
			p.Blast.Unattributed = []BlastUnattributedSummary{}
		}
		if p.Blast.Seeds == nil {
			p.Blast.Seeds = []string{}
		}
	}
	if p.Widened == nil {
		p.Widened = []Widening{}
	}
	if p.Selected == nil {
		p.Selected = []Selected{}
	}
	if p.Dropped == nil {
		p.Dropped = []Dropped{}
	}
	if p.Notices == nil {
		p.Notices = []string{}
	}
	for i := range p.Selected {
		s := &p.Selected[i]
		if s.Units == nil {
			s.Units = []Unit{}
		}
		if s.Files == nil {
			s.Files = []string{}
		}
		if s.Seeds == nil {
			s.Seeds = []string{}
		}
	}
}

// RustTarget is one cargo target, from `cargo metadata`.
type RustTarget struct {
	Name  string
	Kinds []string
	Src   string // repository-relative
	Test  bool
	// Gated is true when the target has required-features, so cargo may skip it.
	Gated bool
}

func (t RustTarget) is(kind string) bool {
	for _, k := range t.Kinds {
		if k == kind {
			return true
		}
	}
	return false
}

// isLib reports a library target in any crate type.
func (t RustTarget) isLib() bool {
	return t.is("lib") || t.is("rlib") || t.is("proc-macro") || t.is("dylib") || t.is("cdylib") || t.is("staticlib")
}

// RustPackage is one workspace member.
type RustPackage struct {
	Name    string
	Dir     string // repository-relative
	Targets []RustTarget
}

// RustWorkspace is the authority for which targets exist.
type RustWorkspace struct {
	Packages []RustPackage
	// DriverClosure names the members compiled into a binary Go tests run.
	DriverClosure map[string]bool
	// Dependents maps a member to every other member that depends on it,
	// transitively, through normal, build and dev edges on any platform. A
	// crate selected without them would be built with fewer features than the
	// full suite's --workspace builds it with.
	Dependents map[string][]string
}

// GoPackage is one `go list` package.
type GoPackage struct {
	ImportPath string
	Dir        string   // repository-relative
	GoFiles    []string // repository-relative, non-test
	TestFiles  []string // repository-relative, in-package and external
	Imports    []string // every import of the package and of its tests
}

// GoWorkspace is the Go module's package list.
type GoWorkspace struct {
	Module   string
	Packages []GoPackage
}

// TypeScriptPackage is one package.json root with a recognized test runner.
type TypeScriptPackage struct {
	Name   string // package.json "name", or Dir when unnamed
	Dir    string // repository-relative ("." for repo root)
	Runner string // "vitest", "jest", or "node"
}

// TypeScriptWorkspace is the set of discovered TypeScript/JS test packages.
type TypeScriptWorkspace struct {
	Packages []TypeScriptPackage
}

// PythonRoot is one pyproject.toml or pytest.ini project root.
type PythonRoot struct {
	Dir string // repository-relative ("." for repo root)
}

// PythonWorkspace is the set of discovered Python test roots.
type PythonWorkspace struct {
	Roots []PythonRoot
}

// SwiftPackage is one Package.swift root.
type SwiftPackage struct {
	Name string // Package(name: ...), or Dir when unnamed
	Dir  string // repository-relative ("." for repo root)
}

// SwiftWorkspace is the set of discovered SwiftPM packages.
type SwiftWorkspace struct {
	Packages []SwiftPackage
}

// Inputs is everything BuildPlan decides from. Every field that comes from a
// process arrives with the error that process returned, so BuildPlan, not its
// caller, decides that a failed question widens the selection.
type Inputs struct {
	Base, Head, Trigger string
	BaseErr             error

	Blast    *devmap.Blast
	BlastErr error

	GitChanged []string
	GitErr     error

	Rust    *RustWorkspace
	RustErr error

	Go    *GoWorkspace
	GoErr error

	TypeScript    *TypeScriptWorkspace
	TypeScriptErr error

	Python    *PythonWorkspace
	PythonErr error

	Swift    *SwiftWorkspace
	SwiftErr error

	// GussetDirs are the repository directories rust/gusset-engine's
	// Cargo.toml path-depends on. That crate is its own cargo workspace and is
	// linked into the Go host through cgo, so a change in any of them reaches
	// Go tests no graph edge shows.
	GussetDirs []string
	GussetErr  error

	// Excludes are the cargo packages the job's full suite leaves out.
	Excludes []string
	RustDir  string // repository-relative, where cargo runs
	GoDir    string // repository-relative, where go runs
}

// DefaultRustExcludes is rust.yml's `--exclude` list for its `Test` step: the
// analysis-plane crates that analysis-plane.yml tests. The universe of this
// job's full suite is the workspace less these, exactly as rust.yml's.
var DefaultRustExcludes = []string{"dc-glob", "dc-proc", "dc-redact", "dc-redact-cli", "dc-grep", "dc-store", "dc-verify", "dc-evidence", "dc-parity"}

const (
	maxSeedsKept   = 100
	maxSeedsPerCmd = 20
)

// everythingTrigger names the paths whose change can alter what any test
// means without touching a symbol the graph indexes.
func everythingTrigger(p, rustDir string) (string, bool) {
	switch path.Base(p) {
	case "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "rust-toolchain", "build.rs":
		return "build definition " + p, true
	case "go.mod", "go.sum", "go.work", "go.work.sum":
		return "Go module definition " + p, true
	case "package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lock", "bun.lockb",
		"tsconfig.json",
		"vitest.config.ts", "vitest.config.js", "vitest.config.mts", "vitest.config.mjs",
		"jest.config.ts", "jest.config.js", "jest.config.cjs", "jest.config.mjs", "jest.config.json":
		return "TypeScript/JS build or test config " + p, true
	case "pyproject.toml", "pytest.ini", "setup.py", "setup.cfg",
		"requirements.txt", "poetry.lock", "uv.lock", "Pipfile", "Pipfile.lock", "tox.ini":
		return "Python build or test config " + p, true
	case "Package.swift", "Package.resolved":
		return "Swift package manifest " + p, true
	}
	if strings.HasPrefix(p, ".github/") {
		return "workflow or action " + p, true
	}
	for _, dir := range []string{"testsupport", "testdata", "vendor"} {
		if strings.HasPrefix(p, rustDir+"/"+dir+"/") {
			return rustDir + "/" + dir + "/ fixture or harness " + p, true
		}
	}
	return "", false
}

// BuildPlan decides what the fast phase runs.
//
// On main, train/**, the nightly schedule and manual dispatch the selection is
// an ordering and a measurement: the full suite runs after it. On a pull
// request it is the gate, unless `scope` sends the run to the full suite (an
// "everything" plan, an empty one, one it cannot read). That is why every doubt
// widens it: a widening costs time, a narrowing that misses a test costs a red
// main, which auto-revert.yml then proposes to revert.
func BuildPlan(in Inputs) Plan {
	p := Plan{
		Schema: planSchema, Base: in.Base, Head: in.Head, Trigger: in.Trigger,
		Widened: []Widening{}, Selected: []Selected{}, Dropped: []Dropped{}, Notices: []string{},
		Full: fullCommands(in),
	}
	everything := func(reason string) Plan {
		p.Everything = true
		p.Selected = []Selected{}
		p.Widened = append(p.Widened, Widening{Scope: "everything", Reason: reason})
		return p
	}

	switch {
	case in.BaseErr != nil:
		return everything("the change base could not be resolved: " + in.BaseErr.Error())
	case in.BlastErr != nil:
		return everything("devmap blast failed: " + in.BlastErr.Error())
	case in.Blast == nil:
		return everything("devmap blast returned no answer")
	case in.GitErr != nil:
		return everything("git diff failed: " + in.GitErr.Error())
	case in.RustErr != nil:
		return everything("cargo metadata failed: " + in.RustErr.Error())
	case in.Rust == nil:
		return everything("cargo metadata returned no answer")
	case in.GoErr != nil:
		return everything("go list failed: " + in.GoErr.Error())
	case in.Go == nil:
		return everything("go list returned no answer")
	case in.TypeScriptErr != nil:
		return everything("TypeScript workspace discovery failed: " + in.TypeScriptErr.Error())
	case in.PythonErr != nil:
		return everything("Python workspace discovery failed: " + in.PythonErr.Error())
	case in.SwiftErr != nil:
		return everything("Swift workspace discovery failed: " + in.SwiftErr.Error())
	case in.GussetErr != nil:
		return everything("rust/gusset-engine's dependencies could not be read: " + in.GussetErr.Error())
	}
	blast := in.Blast
	p.Blast = summarize(blast)

	// The graph answers about the tree it was built from. A blast from another
	// head describes a change that is not the one under test.
	if head := blast.Head(); head == "" || head != in.Head {
		return everything(fmt.Sprintf("the devmap index head %q is not the checked-out head %q", head, in.Head))
	}

	for _, file := range changedPaths(in) {
		if reason, ok := everythingTrigger(file, in.RustDir); ok {
			return everything(reason)
		}
	}
	// A file outside the supported languages (or belonging to a language with
	// no discovered workspace in this repository) has no rule here for which
	// test reads it: a script a test spawns, a fixture it includes. The graph
	// may index it and still have no edge to the test, so it cannot be trusted
	// to select.
	for _, file := range changedPaths(in) {
		if !isPlannableChangedFile(file, in) {
			return everything(file + " changed with no graph edge to a test")
		}
	}
	// rust/gusset-engine is a second cargo workspace, linked into Go through
	// cgo. A change in a crate it depends on (dc-glob) is a change in the
	// library Go's policy and cmd/devcouncil tests link, which no graph edge
	// shows and no closure of the main workspace covers. The rule is pinned
	// rather than computed: any such change runs everything.
	for _, file := range changedPaths(in) {
		for _, dir := range in.GussetDirs {
			if strings.HasPrefix(file, dir+"/") {
				return everything(file + " is in " + dir + ", which rust/gusset-engine depends on and Go links through cgo")
			}
		}
	}
	sel := newSelection(in)
	// Every changed Rust or Go file is placed or refused. A refusal is a path
	// the mapping has no rule for, and the answer is everything.
	for _, file := range changedPaths(in) {
		if reason, ok := sel.place(file); !ok {
			return everything(reason)
		}
	}

	cls := blast.ClassifyCompleteness()
	if cls.UnattributedMismatch {
		return everything("devmap blast's change_unattributed and unattributed list disagree")
	}
	for _, sig := range cls.Signals {
		switch sig.Class {
		case devmap.BlastSignalCapLimit:
			// The selection is a lower bound, and it is meant to be: widening
			// here selects everything on every real change, because the walk
			// stops at its depth cap on all of them. The full suite gates and
			// the audit prices the cap.
			p.Notices = append(p.Notices, fmt.Sprintf("blast %s (%s): the selection is a lower bound; the full suite gates", sig.RawKind, describeLimit(sig)))
		case devmap.BlastSignalOwnersUnavailable:
			p.Notices = append(p.Notices, "blast owners_unavailable: ownership is not used to select")
		case devmap.BlastSignalOutsideEverySymbol:
			scope, ok := sel.widenOwner(sig.Path, sig.RawKind)
			if !ok {
				return everything("a change outside any symbol has no owning test unit: " + sig.Path)
			}
			if scope != "" {
				p.Widened = append(p.Widened, Widening{Scope: scope, Reason: "change_unattributed: " + sig.Path + " (" + sig.RawKind + ")"})
			}
		default:
			return everything(describeBlastEscalation(sig))
		}
	}

	if scope, reason, ok := crossProcess(in, changedPaths(in)); ok {
		sel.widenGoImporters(in.Go)
		p.Widened = append(p.Widened, Widening{Scope: scope, Reason: reason})
	}

	for _, t := range blast.Tests {
		if reason, ok := sel.place(t.Path); !ok {
			// A test the graph reached that no rule places is not a reason to
			// run it: it is outside what the full suite runs. It is logged.
			sel.drop(t.Path, reason)
		}
	}
	p.Selected = sel.commands(blast.Seeds)
	p.Dropped = sel.dropped
	// A selected command that is the full suite's own command for its kind gives
	// no signal the full suite does not, and runs the same tests twice. What to
	// do about it depends on the kind, because the rest of the selection may
	// still be a real fast phase:
	//   - a full cargo command is the expensive rerun, so the plan is everything;
	//   - a full go command is dropped and logged when another command remains,
	//     and is everything only when it was the whole selection.
	kept := []Selected{}
	var goFull string
	for _, s := range p.Selected {
		reason, full := runsFullSuite(in, s)
		switch {
		case !full:
			kept = append(kept, s)
		case s.Units[0].Kind == "rust":
			return everything(reason)
		default:
			goFull = reason
		}
	}
	if goFull != "" {
		if len(kept) == 0 {
			return everything(goFull)
		}
		p.DeferredFull = append(p.DeferredFull, "go")
		p.Notices = append(p.Notices, goFull+"; that command is dropped from the fast phase and the full suite runs it")
	}
	p.Selected = kept
	return p
}

// runsFullSuite reports whether a selected command runs every package the job's
// full suite runs for its kind: every non-excluded workspace member for cargo,
// every package with tests for go. A crate in Excludes is not in the cargo
// universe, so naming it changes nothing.
func runsFullSuite(in Inputs, s Selected) (string, bool) {
	if len(s.Units) == 0 {
		return "", false
	}
	have := map[string]bool{}
	for _, u := range s.Units {
		have[u.Pkg] = true
	}
	kind := s.Units[0].Kind
	universe := 0
	switch kind {
	case "rust":
		excluded := map[string]bool{}
		for _, ex := range in.Excludes {
			excluded[ex] = true
		}
		for _, pkg := range in.Rust.Packages {
			if excluded[pkg.Name] {
				continue
			}
			universe++
			if !have[pkg.Name] {
				return "", false
			}
		}
	case "go":
		for _, pkg := range in.Go.Packages {
			if len(pkg.TestFiles) == 0 {
				continue
			}
			universe++
			if !have[pkg.ImportPath] {
				return "", false
			}
		}
	default:
		return "", false
	}
	if universe == 0 {
		return "", false
	}
	return fmt.Sprintf("the selected %s command runs every package of the full suite (%d), so as a fast phase it would run them twice", kind, universe), true
}

func describeBlastEscalation(sig devmap.BlastSignal) string {
	switch sig.Kind {
	case devmap.BlastSignalKindFileNotIndexed:
		return "a changed file is not indexed: " + sig.Path
	case devmap.BlastSignalKindFileRenamed:
		return "a changed file was renamed without content edits: " + sig.Path
	case devmap.BlastSignalKindFileDeleted:
		return "a changed file was deleted: " + sig.Path
	case devmap.BlastSignalKindNoPostImageLines, devmap.BlastSignalKindNoPostImageBinary:
		return "a changed file has no post-image lines: " + sig.Path
	case devmap.BlastSignalKindBasisMismatch:
		return "devmap index basis mismatch for " + sig.Path
	case devmap.BlastSignalKindContentUnavailable:
		return "devmap could not read file content for " + sig.Path
	case devmap.BlastSignalKindBeyondEndOfFile:
		return "changed range falls beyond indexed file length for " + sig.Path
	case devmap.BlastSignalKindPartialCoverage:
		return "devmap blast analyzed only a partial subset of changed files (partial_coverage)"
	case devmap.BlastSignalKindIncompleteUnexplained:
		return "devmap blast reported complete=false without an explained cause"
	case devmap.BlastSignalKindUnknownUnavailable:
		if len(sig.Raw) > 0 {
			return "devmap blast reports " + string(sig.Raw)
		}
		return "devmap blast reports unknown unavailable kind " + sig.RawKind
	case devmap.BlastSignalKindUnknownUnattributed:
		return "devmap blast reported unrecognized unattributed reason " + sig.RawKind + " for " + sig.Path
	default:
		return "devmap blast reported incomplete analysis (" + string(sig.Kind) + ")"
	}
}

func describeLimit(sig devmap.BlastSignal) string {
	var parts []string
	if sig.Depth != nil {
		parts = append(parts, fmt.Sprintf("depth=%d", *sig.Depth))
	}
	if sig.Reached != nil {
		parts = append(parts, fmt.Sprintf("reached=%d", *sig.Reached))
	}
	if len(parts) == 0 {
		return string(sig.Raw)
	}
	return strings.Join(parts, " ")
}

func summarize(b *devmap.Blast) *BlastSummary {
	s := &BlastSummary{
		Change:       b.Change,
		Complete:     b.Complete,
		SeedsTotal:   len(b.Seeds),
		TestsTotal:   len(b.Tests),
		Unavailable:  []json.RawMessage{},
		Unattributed: []BlastUnattributedSummary{},
		Seeds:        []string{},
	}
	for _, u := range b.Unavailable {
		s.Unavailable = append(s.Unavailable, u.Raw)
	}
	for _, u := range b.Unattributed {
		s.Unattributed = append(s.Unattributed, BlastUnattributedSummary{
			Path:   u.Path,
			Reason: u.Reason,
			Status: u.Status,
		})
	}
	for i, seed := range b.Seeds {
		if i == maxSeedsKept {
			break
		}
		s.Seeds = append(s.Seeds, seed.QualifiedName)
	}
	return s
}

// changedPaths is every path either git or the blast calls changed. The union
// is deliberate: a path only one of them reports is exactly the case in which
// one of them is wrong.
func changedPaths(in Inputs) []string {
	seen := map[string]bool{}
	var out []string
	add := func(p string) {
		if p != "" && !seen[p] {
			seen[p] = true
			out = append(out, p)
		}
	}
	for _, p := range in.GitChanged {
		add(p)
	}
	for _, f := range in.Blast.ChangedFiles {
		add(f.Path)
		add(f.RenamedFrom)
	}
	sort.Strings(out)
	return out
}

// crossProcess implements the rule the graph cannot: no edge joins a Rust
// dc-*/devmap-cli source file to the Go tests that run its binary through
// testsupport (gap blast-no-cross-process-rust-to-go-tests-2026-11-06).
func crossProcess(in Inputs, changed []string) (scope, reason string, ok bool) {
	for _, pkg := range in.Rust.Packages {
		if !in.Rust.DriverClosure[pkg.Name] && !strings.HasPrefix(pkg.Name, "dc-") && pkg.Name != "devmap-cli" {
			continue
		}
		for _, file := range changed {
			if strings.HasPrefix(file, pkg.Dir+"/") {
				return "go packages importing testsupport or dc/devmap",
					"cross-process: " + file + " is in " + pkg.Name + ", compiled into a binary Go tests run (gap blast-no-cross-process-rust-to-go-tests-2026-11-06)", true
			}
		}
	}
	return "", "", false
}

// fullCommands is the full suite's cargo command, in one place.
func fullCommands(in Inputs) []Command {
	rust := []string{"cargo", "test", "--locked", "--workspace"}
	for _, ex := range in.Excludes {
		rust = append(rust, "--exclude", ex)
	}
	rust = append(rust, "--no-fail-fast")
	cargo := newCommand(in.RustDir, rust...)
	cargo.Log = "full-rust.log"
	golang := newCommand(in.GoDir, "go", "test", "./...", "-count=1", "-json")
	golang.GoJSON = true
	golang.Log = "full-go.jsonl"
	return []Command{cargo, golang}
}
