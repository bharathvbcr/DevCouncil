package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// Command is one process to run, in the repository-relative directory Dir.
type Command struct {
	Display string   `json:"cmd"`
	Dir     string   `json:"dir"`
	Argv    []string `json:"argv"`
	// GoJSON marks `go test -json`, whose stdout is an event stream.
	GoJSON bool `json:"go_json,omitempty"`
	// Log names the file the command's output is kept in, for the audit.
	Log string `json:"log,omitempty"`
	// Env is added to the process environment. Cargo commands carry
	// CARGO_TERM_COLOR=never, so no ANSI escape can hide a line from the audit.
	Env []string `json:"env,omitempty"`
}

func newCommand(dir string, argv ...string) Command {
	c := Command{Display: strings.Join(argv, " "), Dir: dir, Argv: argv}
	if len(argv) > 0 {
		switch argv[0] {
		case "cargo":
			c.Env = []string{"CARGO_TERM_COLOR=never"}
		case "pytest", "python3":
			c.Env = []string{"PYTHONDONTWRITEBYTECODE=1"}
		}
	}
	return c
}

const (
	// maxCaptured bounds what one query subprocess may hand back. `go list`
	// over this module and `cargo metadata` are a few MiB at most.
	maxCaptured = 64 << 20
	maxStderr   = 1 << 20
)

// runProcess is the one place this program starts a child. The deadline covers
// the fork as well as the process, the whole process group dies with it, and
// the caller supplies the writers (a capped buffer, or a log).
func runProcess(ctx context.Context, timeout time.Duration, dir string, env, argv []string, stdout, stderr io.Writer) error {
	if len(argv) == 0 {
		return errors.New("empty command")
	}
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, argv[0], argv[1:]...)
	proc.ConfigureGroup(cmd)
	cmd.Dir = dir
	if len(env) > 0 {
		cmd.Env = append(os.Environ(), env...)
	}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	cmd.WaitDelay = 2 * time.Second
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return fmt.Errorf("%s did not return within %s", argv[0], timeout)
	}
	if err != nil && errors.Is(ctx.Err(), context.DeadlineExceeded) {
		return fmt.Errorf("%s was stopped at its %s deadline: %w", argv[0], timeout, err)
	}
	return err
}

// Runner answers one question with a child's bounded stdout. It exists so a
// test can make cargo, go or git fail, which a real binary cannot be made to
// do on demand.
type Runner interface {
	Output(ctx context.Context, dir string, argv ...string) ([]byte, error)
}

type execRunner struct{ timeout time.Duration }

func (r execRunner) Output(ctx context.Context, dir string, argv ...string) ([]byte, error) {
	out := &proc.CappedBuffer{Limit: maxCaptured}
	errs := &proc.CappedBuffer{Limit: maxStderr}
	if err := runProcess(ctx, r.timeout, dir, nil, argv, out, errs); err != nil {
		return nil, fmt.Errorf("%s failed: %w%s", strings.Join(argv, " "), err, tail(errs.String()))
	}
	if out.Overflowed() {
		return nil, fmt.Errorf("%s produced more than %d bytes; a partial answer is not a short one", strings.Join(argv, " "), maxCaptured)
	}
	return out.Bytes(), nil
}

func tail(stderr string) string {
	stderr = strings.TrimSpace(stderr)
	if stderr == "" {
		return ""
	}
	const keep = 400
	if len(stderr) > keep {
		stderr = "..." + stderr[len(stderr)-keep:]
	}
	return " (" + strings.ReplaceAll(stderr, "\n", " | ") + ")"
}

// Options are the flags of `plan`.
type Options struct {
	Repo     string // absolute, symlinks resolved
	Devmap   string
	Base     string
	Event    string
	RefName  string
	Before   string
	BaseRef  string
	Trigger  string
	Excludes []string
	RustDir  string
	GoDir    string
	// Timeout bounds each question the plan asks, the devmap blast included.
	Timeout time.Duration
}

// resolveRev turns a revision into a full commit id, refusing anything git
// could read as an option. Delegates to the shared devcouncil/gitrev helper.
func resolveRev(ctx context.Context, run Runner, repo, rev string) (string, error) {
	return gitrev.ResolveRev(ctx, run, repo, rev)
}

// resolveBase picks the revision the change is measured from.
//
//   - an explicit --base wins;
//   - a push to the default branch measures from the commit before it, when
//     that commit is present and not the all-zero id of a new ref;
//   - everything else (a pull request, a push to another branch, a manual run)
//     measures from the merge base with origin/<default branch>.
//
// Any failure is returned, and the caller widens the selection to everything:
// a base that could not be resolved is not an empty change.
func resolveBase(ctx context.Context, run Runner, o Options) (base, head string, err error) {
	head, err = resolveRev(ctx, run, o.Repo, "HEAD")
	if err != nil {
		return "", "", fmt.Errorf("resolve HEAD: %w", err)
	}
	if o.Base != "" {
		base, err = resolveRev(ctx, run, o.Repo, o.Base)
		return base, head, err
	}
	if o.Event == "push" && o.RefName == o.BaseRef && o.Before != "" && !gitrev.IsZeroSHA(o.Before) {
		if !gitrev.IsSHASyntax(o.Before) {
			return "", head, fmt.Errorf("the push's before id %q is not a commit id", o.Before)
		}
		base, err = resolveRev(ctx, run, o.Repo, o.Before)
		if err != nil {
			return "", head, fmt.Errorf("the commit before this push is not in the clone (a force push?): %w", err)
		}
		return base, head, nil
	}
	remote := "origin/" + o.BaseRef
	if _, err := resolveRev(ctx, run, o.Repo, remote); err != nil {
		return "", head, fmt.Errorf("resolve %s: %w", remote, err)
	}
	base, err = gitrev.MergeBase(ctx, run, o.Repo, remote, head)
	if err != nil {
		return "", head, fmt.Errorf("merge-base %s HEAD: %w", remote, err)
	}
	if base == head {
		// HEAD is the default branch's tip (a manual run there): the merge
		// base measures an empty change, which would select nothing. Measure
		// the last commit instead.
		base, err = resolveRev(ctx, run, o.Repo, head+"~1")
		if err != nil {
			return "", head, fmt.Errorf("the change from %s is empty and it has no parent to measure instead: %w", remote, err)
		}
	}
	return base, head, nil
}

// relativeTo returns abs as a slash path under root, resolving symlinks on
// both sides so a /var vs /private/var spelling is not an escape.
func relativeTo(root, abs string) (string, error) {
	resolved, err := filepath.EvalSymlinks(abs)
	if err != nil {
		return "", err
	}
	rel, err := filepath.Rel(root, resolved)
	if err != nil {
		return "", err
	}
	rel = filepath.ToSlash(rel)
	if rel == ".." || strings.HasPrefix(rel, "../") || filepath.IsAbs(rel) {
		return "", fmt.Errorf("%s is outside the repository %s", abs, root)
	}
	return rel, nil
}

// gitChanged lists the paths between base and head, renames split into a
// delete and an add so the old name is not lost.
func gitChanged(ctx context.Context, run Runner, repo, base, head string) ([]string, error) {
	out, err := run.Output(ctx, repo, "git", "diff", "--name-only", "-z", "--no-renames", base, head)
	if err != nil {
		return nil, err
	}
	var paths []string
	for _, p := range bytes.Split(out, []byte{0}) {
		if len(p) > 0 {
			paths = append(paths, string(p))
		}
	}
	return paths, nil
}

type metadataWire struct {
	Packages []struct {
		Name         string `json:"name"`
		ID           string `json:"id"`
		ManifestPath string `json:"manifest_path"`
		Targets      []struct {
			Name    string   `json:"name"`
			Kind    []string `json:"kind"`
			SrcPath string   `json:"src_path"`
			Test    *bool    `json:"test"`
			// RequiredFeatures gate a target: cargo skips it unless they are on.
			RequiredFeatures []string `json:"required-features"`
		} `json:"targets"`
	} `json:"packages"`
	WorkspaceMembers []string `json:"workspace_members"`
	Resolve          *struct {
		Nodes []struct {
			ID   string `json:"id"`
			Deps []struct {
				Pkg      string `json:"pkg"`
				DepKinds []struct {
					Kind *string `json:"kind"`
				} `json:"dep_kinds"`
			} `json:"deps"`
		} `json:"nodes"`
	} `json:"resolve"`
}

// maxResolveNodes bounds the dependency graph read from cargo metadata.
const maxResolveNodes = 200000

// loadRust reads the cargo workspace from `cargo metadata`, which is the
// authority for targets, their sources and their required features.
func loadRust(ctx context.Context, run Runner, repo, rustDir string) (*RustWorkspace, error) {
	out, err := run.Output(ctx, filepath.Join(repo, rustDir), "cargo", "metadata", "--format-version", "1", "--locked")
	if err != nil {
		return nil, err
	}
	return decodeMetadata(out, repo)
}

func decodeMetadata(raw []byte, repo string) (*RustWorkspace, error) {
	var w metadataWire
	if err := json.Unmarshal(raw, &w); err != nil {
		return nil, fmt.Errorf("cargo metadata returned unparseable output: %w", err)
	}
	if len(w.WorkspaceMembers) == 0 || len(w.Packages) == 0 {
		return nil, errors.New("cargo metadata names no workspace members")
	}
	member := map[string]bool{}
	for _, id := range w.WorkspaceMembers {
		member[id] = true
	}
	ws := &RustWorkspace{}
	for _, p := range w.Packages {
		if !member[p.ID] {
			continue
		}
		if p.Name == "" || p.ManifestPath == "" {
			return nil, fmt.Errorf("cargo metadata package %q has no manifest path", p.Name)
		}
		dir, err := relativeTo(repo, filepath.Dir(p.ManifestPath))
		if err != nil {
			return nil, fmt.Errorf("package %s: %w", p.Name, err)
		}
		pkg := RustPackage{Name: p.Name, Dir: dir}
		for _, t := range p.Targets {
			if t.Name == "" || len(t.Kind) == 0 || t.SrcPath == "" || t.Test == nil {
				return nil, fmt.Errorf("cargo metadata target %q of %s lacks name, kind, src_path or test", t.Name, p.Name)
			}
			src, err := relativeTo(repo, t.SrcPath)
			if err != nil {
				return nil, fmt.Errorf("target %s of %s: %w", t.Name, p.Name, err)
			}
			pkg.Targets = append(pkg.Targets, RustTarget{Name: t.Name, Kinds: t.Kind, Src: src, Test: *t.Test, Gated: len(t.RequiredFeatures) > 0})
		}
		ws.Packages = append(ws.Packages, pkg)
	}
	if len(ws.Packages) == 0 {
		return nil, errors.New("no cargo package is a workspace member")
	}
	closure, err := driverClosure(&w, ws)
	if err != nil {
		return nil, err
	}
	ws.DriverClosure = closure
	ws.Dependents = dependents(&w, ws)
	return ws, nil
}

// dependents is, for each member, the members that depend on it transitively.
// Every edge counts, dev and build edges and platform-specific ones included
// (cargo metadata lists all platforms): over-selection costs a little fast
// phase time, under-selection builds a crate with fewer features than the full
// suite does. driverClosure has already refused a missing resolve graph.
func dependents(w *metadataWire, ws *RustWorkspace) map[string][]string {
	nameOf, idOf, member := map[string]string{}, map[string]string{}, map[string]bool{}
	for _, p := range w.Packages {
		nameOf[p.ID], idOf[p.Name] = p.Name, p.ID
	}
	for _, pkg := range ws.Packages {
		member[pkg.Name] = true
	}
	rev := map[string][]string{}
	for _, n := range w.Resolve.Nodes {
		for _, d := range n.Deps {
			rev[d.Pkg] = append(rev[d.Pkg], n.ID)
		}
	}
	out := map[string][]string{}
	for _, pkg := range ws.Packages {
		for id := range reach([]string{idOf[pkg.Name]}, rev) {
			if name := nameOf[id]; name != pkg.Name && member[name] {
				out[pkg.Name] = append(out[pkg.Name], name)
			}
		}
		sort.Strings(out[pkg.Name])
	}
	return out
}

// reach is every node reachable from start over edges, start included.
func reach(start []string, edges map[string][]string) map[string]bool {
	seen := map[string]bool{}
	for len(start) > 0 {
		n := start[0]
		start = start[1:]
		if !seen[n] {
			seen[n] = true
			start = append(start, edges[n]...)
		}
	}
	return seen
}

// driverClosure is the set of workspace members compiled into a binary a Go
// test runs: devmap-cli and every dc-* package with a bin target, and what they
// depend on through normal or build edges. The graph has no edge from Rust
// source to the Go tests that exec these binaries, so a change in any member of
// the closure selects those Go packages (see crossProcess).
func driverClosure(w *metadataWire, ws *RustWorkspace) (map[string]bool, error) {
	if w.Resolve == nil || len(w.Resolve.Nodes) == 0 {
		return nil, errors.New("cargo metadata carries no resolve graph, so the binaries' dependency closure is unknown")
	}
	if len(w.Resolve.Nodes) > maxResolveNodes {
		return nil, fmt.Errorf("cargo metadata's resolve graph has %d nodes, over the %d bound", len(w.Resolve.Nodes), maxResolveNodes)
	}
	nameOf := map[string]string{}
	for _, p := range w.Packages {
		nameOf[p.ID] = p.Name
	}
	deps := map[string][]string{}
	for _, n := range w.Resolve.Nodes {
		for _, d := range n.Deps {
			dev := len(d.DepKinds) > 0
			for _, k := range d.DepKinds {
				if k.Kind == nil || *k.Kind != "dev" {
					dev = false
				}
			}
			if !dev {
				deps[n.ID] = append(deps[n.ID], d.Pkg)
			}
		}
	}
	idOf := map[string]string{}
	for _, p := range w.Packages {
		idOf[p.Name] = p.ID
	}
	var queue []string
	for _, pkg := range ws.Packages {
		hasBin := false
		for _, t := range pkg.Targets {
			hasBin = hasBin || t.is("bin")
		}
		if pkg.Name == "devmap-cli" || (strings.HasPrefix(pkg.Name, "dc-") && hasBin) {
			queue = append(queue, idOf[pkg.Name])
		}
	}
	closure := map[string]bool{}
	for id := range reach(queue, deps) {
		closure[nameOf[id]] = true
	}
	return closure, nil
}

type goListWire struct {
	ImportPath   string   `json:"ImportPath"`
	Dir          string   `json:"Dir"`
	GoFiles      []string `json:"GoFiles"`
	TestGoFiles  []string `json:"TestGoFiles"`
	XTestGoFiles []string `json:"XTestGoFiles"`
	Imports      []string `json:"Imports"`
	TestImports  []string `json:"TestImports"`
	XTestImports []string `json:"XTestImports"`
	Module       *struct {
		Path string `json:"Path"`
	} `json:"Module"`
	Error *struct {
		Err string `json:"Err"`
	} `json:"Error"`
	DepsErrors []struct {
		Err string `json:"Err"`
	} `json:"DepsErrors"`
}

// loadGo reads the module's packages. Any package `go list` reports an error
// for fails the whole read: a package that cannot be listed cannot be mapped,
// and quietly omitting it would hide its tests from the selection.
func loadGo(ctx context.Context, run Runner, repo, goDir string) (*GoWorkspace, error) {
	out, err := run.Output(ctx, filepath.Join(repo, goDir), "go", "list", "-json", "./...")
	if err != nil {
		return nil, err
	}
	return decodeGoList(out, repo)
}

func decodeGoList(raw []byte, repo string) (*GoWorkspace, error) {
	ws := &GoWorkspace{}
	dec := json.NewDecoder(bytes.NewReader(raw))
	for {
		var p goListWire
		if err := dec.Decode(&p); errors.Is(err, io.EOF) {
			break
		} else if err != nil {
			return nil, fmt.Errorf("go list returned unparseable output: %w", err)
		}
		if p.Error != nil || len(p.DepsErrors) > 0 {
			return nil, fmt.Errorf("go list reports an error for %s", p.ImportPath)
		}
		if p.ImportPath == "" || p.Dir == "" || p.Module == nil || p.Module.Path == "" {
			return nil, fmt.Errorf("go list package %q lacks ImportPath, Dir or Module", p.ImportPath)
		}
		if ws.Module == "" {
			ws.Module = p.Module.Path
		} else if ws.Module != p.Module.Path {
			return nil, fmt.Errorf("go list spans modules %s and %s", ws.Module, p.Module.Path)
		}
		dir, err := relativeTo(repo, p.Dir)
		if err != nil {
			return nil, fmt.Errorf("package %s: %w", p.ImportPath, err)
		}
		pkg := GoPackage{ImportPath: p.ImportPath, Dir: dir}
		for _, f := range p.GoFiles {
			pkg.GoFiles = append(pkg.GoFiles, dir+"/"+f)
		}
		for _, f := range append(append([]string{}, p.TestGoFiles...), p.XTestGoFiles...) {
			pkg.TestFiles = append(pkg.TestFiles, dir+"/"+f)
		}
		pkg.Imports = append(append(append([]string{}, p.Imports...), p.TestImports...), p.XTestImports...)
		ws.Packages = append(ws.Packages, pkg)
	}
	if len(ws.Packages) == 0 {
		return nil, errors.New("go list returned no packages")
	}
	return ws, nil
}

// gather asks every question the plan depends on. It never returns early: each
// answer carries its own error, and BuildPlan turns any of them into a full
// run, so a failure of one source is not decided here by whichever came first.
func gather(ctx context.Context, run Runner, o Options, readFile func(string) ([]byte, error)) Inputs {
	in := Inputs{Trigger: o.Trigger, Excludes: o.Excludes, RustDir: o.RustDir, GoDir: o.GoDir}
	in.GussetDirs, in.GussetErr = gussetDependencies(o.RustDir, readFile)
	in.Base, in.Head, in.BaseErr = resolveBase(ctx, run, o)
	if in.BaseErr == nil {
		in.GitChanged, in.GitErr = gitChanged(ctx, run, o.Repo, in.Base, in.Head)
		client := devmap.New(o.Devmap, o.Repo)
		client.Timeout = o.Timeout
		in.Blast, in.BlastErr = client.Blast(ctx, in.Base)
	}
	in.Rust, in.RustErr = loadRust(ctx, run, o.Repo, o.RustDir)
	in.Go, in.GoErr = loadGo(ctx, run, o.Repo, o.GoDir)
	in.TypeScript, in.TypeScriptErr = discoverTypeScript(o.Repo)
	in.Python, in.PythonErr = discoverPython(o.Repo)
	in.Swift, in.SwiftErr = discoverSwift(o.Repo)
	return in
}

func shouldSkipWalkDir(name string) bool {
	switch name {
	case ".git", "node_modules", "target", ".build", "vendor", ".venv", "venv", "__pycache__", "testdata", "dist", "build":
		return true
	}
	return false
}

type packageJSONWire struct {
	Name            string            `json:"name"`
	Scripts         map[string]string `json:"scripts"`
	Dependencies    map[string]string `json:"dependencies"`
	DevDependencies map[string]string `json:"devDependencies"`
}

func detectTSRunner(raw []byte) (name, runner string, err error) {
	var m packageJSONWire
	if err := json.Unmarshal(raw, &m); err != nil {
		return "", "", err
	}
	testScript := m.Scripts["test"]
	hasToken := func(tok string) bool {
		for _, field := range strings.Fields(testScript) {
			trimmed := strings.Trim(field, `"'`)
			if trimmed == tok || strings.HasSuffix(trimmed, "/"+tok) {
				return true
			}
		}
		return false
	}
	if _, ok := m.DevDependencies["vitest"]; ok || m.Dependencies["vitest"] != "" || hasToken("vitest") {
		return m.Name, "vitest", nil
	}
	if _, ok := m.DevDependencies["jest"]; ok || m.Dependencies["jest"] != "" || hasToken("jest") {
		return m.Name, "jest", nil
	}
	if hasToken("node") && hasToken("--test") {
		return m.Name, "node", nil
	}
	return m.Name, "", nil
}

// discoverTypeScript walks repo for package.json manifests and registers those
// with a recognized test runner (vitest, jest, or node --test). A malformed
// package.json returns an error so BuildPlan fails closed to everything.
func discoverTypeScript(repo string) (*TypeScriptWorkspace, error) {
	if repo == "" {
		return nil, nil
	}
	ws := &TypeScriptWorkspace{}
	err := filepath.WalkDir(repo, func(p string, d os.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			if p != repo && shouldSkipWalkDir(d.Name()) {
				return filepath.SkipDir
			}
			return nil
		}
		if d.Name() != "package.json" {
			return nil
		}
		raw, err := os.ReadFile(p)
		if err != nil {
			return err
		}
		name, runner, err := detectTSRunner(raw)
		if err != nil {
			rel, _ := filepath.Rel(repo, p)
			return fmt.Errorf("parse %s: %w", filepath.ToSlash(rel), err)
		}
		if runner == "" {
			return nil
		}
		relDir, err := filepath.Rel(repo, filepath.Dir(p))
		if err != nil {
			return err
		}
		relDir = filepath.ToSlash(relDir)
		if name == "" {
			name = relDir
		}
		ws.Packages = append(ws.Packages, TypeScriptPackage{Name: name, Dir: relDir, Runner: runner})
		return nil
	})
	if err != nil {
		return nil, err
	}
	if len(ws.Packages) == 0 {
		return nil, nil
	}
	sort.Slice(ws.Packages, func(i, j int) bool { return ws.Packages[i].Dir < ws.Packages[j].Dir })
	return ws, nil
}

func validateTOMLBasic(text string) bool {
	if strings.TrimSpace(text) == "" || strings.ContainsRune(text, 0) {
		return false
	}
	for _, rawLine := range strings.Split(text, "\n") {
		line := strings.TrimSpace(rawLine)
		if idx := strings.IndexByte(line, '#'); idx >= 0 {
			line = strings.TrimSpace(line[:idx])
		}
		if strings.HasPrefix(line, "[") && !strings.HasSuffix(line, "]") {
			return false
		}
	}
	return true
}

// discoverPython walks repo for pyproject.toml or pytest.ini project roots.
// Malformed manifests return an error so BuildPlan fails closed to everything.
func discoverPython(repo string) (*PythonWorkspace, error) {
	if repo == "" {
		return nil, nil
	}
	seen := map[string]bool{}
	ws := &PythonWorkspace{}
	err := filepath.WalkDir(repo, func(p string, d os.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			if p != repo && shouldSkipWalkDir(d.Name()) {
				return filepath.SkipDir
			}
			return nil
		}
		if d.Name() != "pyproject.toml" && d.Name() != "pytest.ini" {
			return nil
		}
		raw, err := os.ReadFile(p)
		if err != nil {
			return err
		}
		if !validateTOMLBasic(string(raw)) {
			rel, _ := filepath.Rel(repo, p)
			return fmt.Errorf("malformed Python manifest %s", filepath.ToSlash(rel))
		}
		relDir, err := filepath.Rel(repo, filepath.Dir(p))
		if err != nil {
			return err
		}
		relDir = filepath.ToSlash(relDir)
		if !seen[relDir] {
			seen[relDir] = true
			ws.Roots = append(ws.Roots, PythonRoot{Dir: relDir})
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	if len(ws.Roots) == 0 {
		return nil, nil
	}
	sort.Slice(ws.Roots, func(i, j int) bool { return ws.Roots[i].Dir < ws.Roots[j].Dir })
	return ws, nil
}

var swiftPackageNameRe = regexp.MustCompile(`name\s*:\s*"([^"]+)"`)

// discoverSwift walks repo for Package.swift manifests. Malformed manifests
// return an error so BuildPlan fails closed to everything.
func discoverSwift(repo string) (*SwiftWorkspace, error) {
	if repo == "" {
		return nil, nil
	}
	ws := &SwiftWorkspace{}
	err := filepath.WalkDir(repo, func(p string, d os.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			if p != repo && shouldSkipWalkDir(d.Name()) {
				return filepath.SkipDir
			}
			return nil
		}
		if d.Name() != "Package.swift" {
			return nil
		}
		raw, err := os.ReadFile(p)
		if err != nil {
			return err
		}
		text := string(raw)
		if strings.TrimSpace(text) == "" || strings.ContainsRune(text, 0) || !strings.Contains(text, "Package(") {
			rel, _ := filepath.Rel(repo, p)
			return fmt.Errorf("malformed Swift manifest %s", filepath.ToSlash(rel))
		}
		relDir, err := filepath.Rel(repo, filepath.Dir(p))
		if err != nil {
			return err
		}
		relDir = filepath.ToSlash(relDir)
		name := relDir
		if m := swiftPackageNameRe.FindStringSubmatch(text); len(m) == 2 && m[1] != "" {
			name = m[1]
		}
		ws.Packages = append(ws.Packages, SwiftPackage{Name: name, Dir: relDir})
		return nil
	})
	if err != nil {
		return nil, err
	}
	if len(ws.Packages) == 0 {
		return nil, nil
	}
	sort.Slice(ws.Packages, func(i, j int) bool { return ws.Packages[i].Dir < ws.Packages[j].Dir })
	return ws, nil
}

var cargoPath = regexp.MustCompile(`path\s*=\s*"([^"]+)"`)

// gussetDependencies names the in-repository crates rust/gusset-engine's
// Cargo.toml path-depends on, read from the manifest rather than listed here, so
// a dependency added there is covered without a change to this program. A path
// that leaves the repository (the Gusset sibling checkout) is not ours to watch.
// A manifest that names no in-repository dependency is an error: this one
// names dc-glob, and an empty answer would be the rule silently gone.
func gussetDependencies(rustDir string, readFile func(string) ([]byte, error)) ([]string, error) {
	engine := rustDir + "/gusset-engine"
	body, err := readFile(engine + "/Cargo.toml")
	if err != nil {
		return nil, err
	}
	var dirs []string
	seen := map[string]bool{}
	for _, line := range strings.Split(string(body), "\n") {
		if strings.HasPrefix(strings.TrimSpace(line), "#") {
			continue
		}
		m := cargoPath.FindStringSubmatch(line)
		if m == nil {
			continue
		}
		dir := path.Clean(engine + "/" + m[1])
		if dir == ".." || strings.HasPrefix(dir, "../") || path.IsAbs(dir) || seen[dir] {
			continue
		}
		seen[dir] = true
		dirs = append(dirs, dir)
	}
	if len(dirs) == 0 {
		return nil, errors.New(engine + "/Cargo.toml names no path dependency inside the repository")
	}
	sort.Strings(dirs)
	return dirs, nil
}
