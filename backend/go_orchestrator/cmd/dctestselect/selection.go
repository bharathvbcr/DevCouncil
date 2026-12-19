package main

import (
	"fmt"
	"path"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// unitSel is what one cargo package or Go package contributes to the selection.
// A crate is selected whole (every target `cargo test -p` runs: lib, every bin
// including auto-discovered ones, every test, the doctests). Nothing narrower
// exists: a module path libtest prints is not a path the source tree spells
// (`#[path]`, `include!`), and a per-target choice misses a file another target
// includes.
//
// skipped marks a crate the full suite excludes: a change in it is logged and
// the crate is not run, but its non-excluded dependents are selected through
// the same reverse closure, because the full suite builds them against it.
type unitSel struct {
	dir, why  string
	files     map[string]bool
	testFiles map[string]bool
	wholeUnit bool
	skipped   bool
}

// selection maps changed and reached paths onto the commands the job's full
// suite also runs. A path inside the mapping is placed; a path it cannot place
// is refused with a reason, and the caller runs everything.
//
// Drift guardrail: keep runner selection and command-flag rules aligned with
// Manvi/manvi/serve/pr_review_verify.go:
//   - Go: `go test -count=1 -json <importPaths...>`
//   - Rust: `cargo test --locked -p <crate>... --no-fail-fast`
//   - TypeScript/JS (.ts/.tsx/.mts/.cts/.js/.jsx/.mjs/.cjs, excluding .d.ts):
//     nearest package.json with runner priority vitest > jest > node --test:
//   - vitest: `npx --no-install vitest run [files...]`
//   - jest:   `npx --no-install jest --no-cache [--runTestsByPath files...]`
//   - node:   `node --test [files...]`
//   - Python (.py): nearest pyproject.toml or pytest.ini ->
//     `pytest -p no:cacheprovider [targets...]` with PYTHONDONTWRITEBYTECODE=1
//     (conftest.py maps to its containing directory).
//   - Swift (.swift): nearest Package.swift ->
//     `swift test [--filter f1|f2]`
//     where Tests/<Target>/.../<Stem>.swift -> `<Target>.<Stem>` (else `<Stem>`).
type selection struct {
	in       Inputs
	excluded map[string]bool
	rust     map[string]*unitSel
	gos      map[string]*unitSel
	ts       map[string]*unitSel
	python   map[string]*unitSel
	swift    map[string]*unitSel
	dropped  []Dropped
}

func newSelection(in Inputs) *selection {
	s := &selection{
		in:       in,
		excluded: map[string]bool{},
		rust:     map[string]*unitSel{},
		gos:      map[string]*unitSel{},
		ts:       map[string]*unitSel{},
		python:   map[string]*unitSel{},
		swift:    map[string]*unitSel{},
	}
	for _, ex := range in.Excludes {
		s.excluded[ex] = true
	}
	return s
}

func (s *selection) drop(p, reason string) {
	s.dropped = append(s.dropped, Dropped{Path: p, Reason: reason})
}

// skip records a change in a crate the full suite excludes: logged, not run,
// and its dependents are still selected (see unitSel).
func (s *selection) skip(p string, pkg RustPackage) {
	s.drop(p, fmt.Sprintf("package %s is excluded from this job's full suite and is not run; its non-excluded dependents are selected", pkg.Name))
	u := unit(s.rust, pkg.Name, pkg.Dir)
	u.skipped = true
	if u.why == "" {
		u.why = p + " changed in excluded " + pkg.Name
	}
}

func (s *selection) rustOwner(p string) (RustPackage, bool) {
	var best RustPackage
	found := false
	for _, pkg := range s.in.Rust.Packages {
		if strings.HasPrefix(p, pkg.Dir+"/") && (!found || len(pkg.Dir) > len(best.Dir)) {
			best, found = pkg, true
		}
	}
	return best, found
}

func (s *selection) goOwner(p string) (GoPackage, bool) {
	if !strings.HasSuffix(p, ".go") {
		return GoPackage{}, false
	}
	for _, pkg := range s.in.Go.Packages {
		if pkg.Dir == path.Dir(p) {
			return pkg, true
		}
	}
	return GoPackage{}, false
}

func dirContains(dir, p string) bool {
	if dir == "" || dir == "." {
		return true
	}
	return strings.HasPrefix(p, dir+"/")
}

func dirSpecificity(dir string) int {
	if dir == "" || dir == "." {
		return 0
	}
	return len(dir)
}

func relToDir(dir, p string) string {
	if dir == "" || dir == "." {
		return p
	}
	return strings.TrimPrefix(p, dir+"/")
}

func (s *selection) tsOwner(p string) (TypeScriptPackage, bool) {
	if s.in.TypeScript == nil || !isTypeScriptFile(p) {
		return TypeScriptPackage{}, false
	}
	var best TypeScriptPackage
	found := false
	for _, pkg := range s.in.TypeScript.Packages {
		if dirContains(pkg.Dir, p) && (!found || dirSpecificity(pkg.Dir) > dirSpecificity(best.Dir)) {
			best, found = pkg, true
		}
	}
	return best, found
}

func (s *selection) pythonOwner(p string) (PythonRoot, bool) {
	if s.in.Python == nil || !strings.HasSuffix(p, ".py") {
		return PythonRoot{}, false
	}
	var best PythonRoot
	found := false
	for _, r := range s.in.Python.Roots {
		if dirContains(r.Dir, p) && (!found || dirSpecificity(r.Dir) > dirSpecificity(best.Dir)) {
			best, found = r, true
		}
	}
	return best, found
}

func (s *selection) swiftOwner(p string) (SwiftPackage, bool) {
	if s.in.Swift == nil || !strings.HasSuffix(p, ".swift") {
		return SwiftPackage{}, false
	}
	var best SwiftPackage
	found := false
	for _, pkg := range s.in.Swift.Packages {
		if dirContains(pkg.Dir, p) && (!found || dirSpecificity(pkg.Dir) > dirSpecificity(best.Dir)) {
			best, found = pkg, true
		}
	}
	return best, found
}

func isTypeScriptFile(p string) bool {
	if strings.HasSuffix(p, ".d.ts") || strings.HasSuffix(p, ".d.mts") || strings.HasSuffix(p, ".d.cts") {
		return false
	}
	for _, ext := range []string{".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"} {
		if strings.HasSuffix(p, ext) {
			return true
		}
	}
	return false
}

func isPlannableChangedFile(p string, in Inputs) bool {
	switch {
	case strings.HasSuffix(p, ".rs"), strings.HasSuffix(p, ".go"):
		return true
	case isTypeScriptFile(p):
		return in.TypeScript != nil && len(in.TypeScript.Packages) > 0
	case strings.HasSuffix(p, ".py"):
		return in.Python != nil && len(in.Python.Roots) > 0
	case strings.HasSuffix(p, ".swift"):
		return in.Swift != nil && len(in.Swift.Packages) > 0
	default:
		return false
	}
}

func isTypeScriptTestFile(p string) bool {
	base := strings.ToLower(path.Base(p))
	for _, marker := range []string{".test.", ".spec."} {
		if strings.Contains(base, marker) {
			return true
		}
	}
	for _, seg := range strings.Split(path.Dir(p), "/") {
		switch strings.ToLower(seg) {
		case "__tests__", "test", "tests", "spec", "specs":
			return true
		}
	}
	return false
}

func isPythonTestFile(p string) bool {
	base := strings.ToLower(path.Base(p))
	if base == "conftest.py" || strings.HasPrefix(base, "test_") || strings.HasSuffix(base, "_test.py") {
		return true
	}
	for _, seg := range strings.Split(path.Dir(p), "/") {
		switch strings.ToLower(seg) {
		case "test", "tests":
			return true
		}
	}
	return false
}

func isSwiftTestFile(p string) bool {
	base := path.Base(p)
	stem := strings.TrimSuffix(base, ".swift")
	if strings.HasSuffix(stem, "Tests") || strings.HasSuffix(stem, "Test") {
		return true
	}
	for _, seg := range strings.Split(path.Dir(p), "/") {
		if seg == "Tests" {
			return true
		}
	}
	return false
}

func swiftTestFilterForRel(relFile string) string {
	base := path.Base(relFile)
	stem := strings.TrimSuffix(base, ".swift")
	if stem == "" || strings.HasPrefix(stem, "-") {
		return ""
	}
	parts := strings.Split(relFile, "/")
	if len(parts) >= 3 && parts[0] == "Tests" && parts[1] != "" && !strings.HasPrefix(parts[1], "-") {
		return parts[1] + "." + stem
	}
	return stem
}

func safeRelArg(rel string) string {
	if strings.HasPrefix(rel, "-") {
		return "./" + rel
	}
	return rel
}

func unit(m map[string]*unitSel, name, dir string) *unitSel {
	if u, ok := m[name]; ok {
		return u
	}
	u := &unitSel{dir: dir, files: map[string]bool{}, testFiles: map[string]bool{}}
	m[name] = u
	return u
}

// widenOwner selects every test of the unit that owns a changed file, for a
// change the graph could not place in a symbol. It returns the scope it
// widened to ("" when the owner is outside the job's universe, and the file is
// logged as dropped) and false when no unit owns the file at all.
func (s *selection) widenOwner(p, reason string) (string, bool) {
	if pkg, ok := s.rustOwner(p); ok {
		if s.excluded[pkg.Name] {
			s.skip(p, pkg)
			return "", true
		}
		unit(s.rust, pkg.Name, pkg.Dir).why = "every target of " + pkg.Name + ": " + p + " changed outside any symbol (" + reason + ")"
		return "crate " + pkg.Name, true
	}
	if pkg, ok := s.goOwner(p); ok {
		unit(s.gos, pkg.ImportPath, pkg.Dir).why = "go test " + pkg.ImportPath + ": " + p + " changed outside any symbol (" + reason + ")"
		return "go package " + pkg.ImportPath, true
	}
	if pkg, ok := s.tsOwner(p); ok {
		u := unit(s.ts, pkg.Dir, pkg.Dir)
		u.wholeUnit = true
		u.why = "typescript tests in " + pkg.Dir + ": " + p + " changed outside any symbol (" + reason + ")"
		return "typescript package " + pkg.unitName(), true
	}
	if r, ok := s.pythonOwner(p); ok {
		u := unit(s.python, r.Dir, r.Dir)
		u.wholeUnit = true
		u.why = "pytest in " + r.Dir + ": " + p + " changed outside any symbol (" + reason + ")"
		return "python root " + r.Dir, true
	}
	if pkg, ok := s.swiftOwner(p); ok {
		u := unit(s.swift, pkg.Dir, pkg.Dir)
		u.wholeUnit = true
		u.why = "swift test in " + pkg.Dir + ": " + p + " changed outside any symbol (" + reason + ")"
		return "swift package " + pkg.unitName(), true
	}
	return "", false
}

func (p TypeScriptPackage) unitName() string {
	if p.Name != "" {
		return p.Name
	}
	return p.Dir
}

func (p SwiftPackage) unitName() string {
	if p.Name != "" {
		return p.Name
	}
	return p.Dir
}

// widenGoImporters selects the Go packages that drive Rust binaries: those
// importing testsupport (which builds dcstore, dcverify and dcgrep) or
// dc/devmap (which execs devmap).
func (s *selection) widenGoImporters(ws *GoWorkspace) {
	drivers := map[string]bool{ws.Module + "/testsupport": true, ws.Module + "/dc/devmap": true}
	for _, pkg := range ws.Packages {
		if len(pkg.TestFiles) == 0 {
			continue
		}
		for _, imp := range pkg.Imports {
			if drivers[imp] {
				unit(s.gos, pkg.ImportPath, pkg.Dir).why = "go test " + pkg.ImportPath + ": it imports " + strings.TrimPrefix(imp, ws.Module+"/") + ", which drives a Rust binary"
				break
			}
		}
	}
}

// place maps one changed or reached .rs or .go path onto the unit that runs
// it, or says why it cannot. The mapping is exactly:
//
//   - any file under a main-workspace member's tests/ or src/ selects that
//     crate;
//   - a Go file selects its package.
//
// Every other path (examples/, benches/, fixtures outside tests/, a crate of
// another cargo workspace, a Go file outside every package of the module) is
// not placed. commands widens each unit to the units that depend on it.
func (s *selection) place(p string) (reason string, ok bool) {
	switch {
	case strings.HasSuffix(p, ".go"):
		pkg, found := s.goOwner(p)
		if !found {
			return p + " is a Go file in no package of the module", false
		}
		gs := unit(s.gos, pkg.ImportPath, pkg.Dir)
		gs.files[p] = true
		if gs.why == "" {
			gs.why = "blast tests"
		}
		return "", true
	case strings.HasSuffix(p, ".rs"):
		pkg, found := s.rustOwner(p)
		if !found {
			return p + " is Rust outside every main-workspace member", false
		}
		rel := strings.TrimPrefix(p, pkg.Dir+"/")
		if !strings.HasPrefix(rel, "src/") && !strings.HasPrefix(rel, "tests/") {
			return p + " is Rust outside src/ and tests/ of " + pkg.Name, false
		}
		if s.excluded[pkg.Name] {
			s.skip(p, pkg)
			return "", true
		}
		ps := unit(s.rust, pkg.Name, pkg.Dir)
		ps.files[p] = true
		if ps.why == "" {
			ps.why = "every target of " + pkg.Name + ": " + p
		}
		return "", true
	case isTypeScriptFile(p):
		pkg, found := s.tsOwner(p)
		if !found {
			return p + " is a TypeScript file in no discovered package", false
		}
		ts := unit(s.ts, pkg.Dir, pkg.Dir)
		ts.files[p] = true
		if isTypeScriptTestFile(p) {
			ts.testFiles[p] = true
		}
		if ts.why == "" {
			ts.why = "typescript tests in " + pkg.Dir
		}
		return "", true
	case strings.HasSuffix(p, ".py"):
		r, found := s.pythonOwner(p)
		if !found {
			return p + " is a Python file in no discovered project root", false
		}
		py := unit(s.python, r.Dir, r.Dir)
		py.files[p] = true
		if isPythonTestFile(p) {
			py.testFiles[p] = true
		}
		if py.why == "" {
			py.why = "pytest in " + r.Dir
		}
		return "", true
	case strings.HasSuffix(p, ".swift"):
		pkg, found := s.swiftOwner(p)
		if !found {
			return p + " is a Swift file in no discovered package", false
		}
		sw := unit(s.swift, pkg.Dir, pkg.Dir)
		sw.files[p] = true
		if isSwiftTestFile(p) {
			sw.testFiles[p] = true
		}
		if sw.why == "" {
			sw.why = "swift test in " + pkg.Dir
		}
		return "", true
	}
	return p + " is not a supported Rust, Go, TypeScript, Python, or Swift file", false
}

func sortedKeys[V any](m map[string]V) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

// commands turns the accumulated selection into at most one cargo command and
// one go command. One cargo command, so cargo unifies the features of the
// selected crates as the full suite's --workspace does; a separate command per
// crate would build each with fewer features than the full suite gives it.
func (s *selection) commands(seeds []devmap.BlastSeed) []Selected {
	out := []Selected{}
	if len(s.rust) > 0 {
		byName := map[string]RustPackage{}
		for _, pkg := range s.in.Rust.Packages {
			byName[pkg.Name] = pkg
		}
		chosen := map[string]bool{}
		for name, u := range s.rust {
			if !u.skipped {
				chosen[name] = true
			}
			for _, dep := range s.in.Rust.Dependents[name] {
				if s.excluded[dep] {
					s.drop(byName[dep].Dir, fmt.Sprintf("package %s depends on %s and is excluded from this job's full suite", dep, name))
				} else {
					chosen[dep] = true
				}
			}
		}
		// A changed excluded crate with no non-excluded dependents leaves nothing
		// to run; a command with no -p would run the whole workspace.
		if len(chosen) > 0 {
			out = append(out, assemble("rust", "dependents", s.rust, chosen, seeds, func(file, dir string) bool { return strings.HasPrefix(file, dir+"/") },
				func(name string) Unit { return rustUnit(byName[name]) },
				func(names []string) Command {
					argv := []string{"cargo", "test", "--locked"}
					for _, n := range names {
						argv = append(argv, "-p", n)
					}
					return newCommand(s.in.RustDir, append(argv, "--no-fail-fast")...)
				}))
		}
	}
	if len(s.gos) > 0 {
		importers := map[string][]string{}
		tested := map[string]bool{}
		for _, pkg := range s.in.Go.Packages {
			tested[pkg.ImportPath] = len(pkg.TestFiles) > 0
			for _, imp := range pkg.Imports {
				importers[imp] = append(importers[imp], pkg.ImportPath)
			}
		}
		chosen := reach(sortedKeys(s.gos), importers)
		for ip := range chosen {
			if !tested[ip] {
				delete(chosen, ip)
			}
		}
		if len(chosen) > 0 {
			out = append(out, assemble("go", "importers", s.gos, chosen, seeds, func(file, dir string) bool { return path.Dir(file) == dir },
				func(name string) Unit { return Unit{Kind: "go", Pkg: name} },
				func(names []string) Command {
					return newCommand(s.in.GoDir, append([]string{"go", "test", "-count=1", "-json"}, names...)...)
				}))
		}
	}
	if len(s.ts) > 0 && s.in.TypeScript != nil {
		byDir := map[string]TypeScriptPackage{}
		for _, pkg := range s.in.TypeScript.Packages {
			byDir[pkg.Dir] = pkg
		}
		for _, dir := range sortedKeys(s.ts) {
			u := s.ts[dir]
			pkg := byDir[dir]
			var relTargets []string
			if !u.wholeUnit && len(u.testFiles) > 0 {
				for _, f := range sortedKeys(u.testFiles) {
					relTargets = append(relTargets, safeRelArg(relToDir(dir, f)))
				}
			}
			var argv []string
			switch pkg.Runner {
			case "vitest":
				argv = append([]string{"npx", "--no-install", "vitest", "run"}, relTargets...)
			case "jest":
				argv = []string{"npx", "--no-install", "jest", "--no-cache"}
				if len(relTargets) > 0 {
					argv = append(argv, "--runTestsByPath")
					argv = append(argv, relTargets...)
				}
			case "node":
				argv = append([]string{"node", "--test"}, relTargets...)
			default:
				continue
			}
			own := seedsUnder(seeds, func(file string) bool { return dirContains(dir, file) })
			out = append(out, Selected{
				Command: logged(newCommand(dir, argv...)),
				Units:   []Unit{{Kind: "typescript", Pkg: pkg.unitName()}},
				Files:   sortedKeys(u.files),
				Seeds:   own,
				Why:     u.why,
			})
		}
	}
	if len(s.python) > 0 && s.in.Python != nil {
		for _, dir := range sortedKeys(s.python) {
			u := s.python[dir]
			targetSet := map[string]bool{}
			if !u.wholeUnit && len(u.testFiles) > 0 {
				for _, f := range sortedKeys(u.testFiles) {
					rel := relToDir(dir, f)
					if strings.EqualFold(path.Base(rel), "conftest.py") {
						targetSet[safeRelArg(path.Dir(rel))] = true
					} else {
						targetSet[safeRelArg(rel)] = true
					}
				}
			}
			argv := append([]string{"pytest", "-p", "no:cacheprovider"}, sortedKeys(targetSet)...)
			own := seedsUnder(seeds, func(file string) bool { return dirContains(dir, file) })
			out = append(out, Selected{
				Command: logged(newCommand(dir, argv...)),
				Units:   []Unit{{Kind: "python", Pkg: dir}},
				Files:   sortedKeys(u.files),
				Seeds:   own,
				Why:     u.why,
			})
		}
	}
	if len(s.swift) > 0 && s.in.Swift != nil {
		byDir := map[string]SwiftPackage{}
		for _, pkg := range s.in.Swift.Packages {
			byDir[pkg.Dir] = pkg
		}
		for _, dir := range sortedKeys(s.swift) {
			u := s.swift[dir]
			pkg := byDir[dir]
			filterSet := map[string]bool{}
			if !u.wholeUnit && len(u.testFiles) > 0 {
				for _, f := range sortedKeys(u.testFiles) {
					if flt := swiftTestFilterForRel(relToDir(dir, f)); flt != "" {
						filterSet[flt] = true
					}
				}
			}
			argv := []string{"swift", "test"}
			if len(filterSet) > 0 {
				argv = append(argv, "--filter", strings.Join(sortedKeys(filterSet), "|"))
			}
			own := seedsUnder(seeds, func(file string) bool { return dirContains(dir, file) })
			out = append(out, Selected{
				Command: logged(newCommand(dir, argv...)),
				Units:   []Unit{{Kind: "swift", Pkg: pkg.unitName()}},
				Files:   sortedKeys(u.files),
				Seeds:   own,
				Why:     u.why,
			})
		}
	}
	return out
}

// rustUnit is a crate as a selected unit, with the test targets cargo runs
// without any feature on: the headers the audit looks for in the log.
func rustUnit(pkg RustPackage) Unit {
	u := Unit{Kind: "rust", Pkg: pkg.Name}
	for _, t := range pkg.Targets {
		if t.Test && !t.Gated {
			u.Runs = append(u.Runs, UnitRun{Src: strings.TrimPrefix(t.Src, pkg.Dir+"/"), Name: strings.ReplaceAll(t.Name, "-", "_")})
		}
	}
	return u
}

// assemble builds the one command of a kind over the chosen units: the changed
// ones (direct) and those that depend on them.
func assemble(kind, label string, direct map[string]*unitSel, chosen map[string]bool, seeds []devmap.BlastSeed,
	under func(file, dir string) bool, unitOf func(name string) Unit, command func(names []string) Command) Selected {
	var units []Unit
	var whys, extra []string
	files := map[string]bool{}
	for _, name := range sortedKeys(direct) {
		whys = append(whys, direct[name].why)
		for f := range direct[name].files {
			files[f] = true
		}
	}
	names := sortedKeys(chosen)
	for _, name := range names {
		units = append(units, unitOf(name))
		if direct[name] == nil {
			extra = append(extra, name)
		}
	}
	why := strings.Join(whys, "; ")
	if len(extra) > 0 {
		why += "; with " + label + " " + strings.Join(extra, ", ")
	}
	own := seedsUnder(seeds, func(file string) bool {
		for _, u := range direct {
			if under(file, u.dir) {
				return true
			}
		}
		return false
	})
	return Selected{Command: logged(command(names)), Units: units, Files: sortedKeys(files), Seeds: own, Why: why}
}

func seedsUnder(seeds []devmap.BlastSeed, in func(file string) bool) []string {
	names := []string{}
	total := 0
	for _, seed := range seeds {
		if !in(seed.FilePath) {
			continue
		}
		total++
		if len(names) < maxSeedsPerCmd {
			names = append(names, seed.QualifiedName)
		}
	}
	if total > len(names) {
		names = append(names, fmt.Sprintf("... and %d more", total-len(names)))
	}
	return names
}

// logged routes a selected command's output into the fast phase's logs, so the
// audit can tell a failure only the selected phase saw from one the full suite
// also had. Go commands run with -json for the same reason.
func logged(c Command) Command {
	if len(c.Argv) == 0 {
		c.Log = "selected-rust.log"
		return c
	}
	switch c.Argv[0] {
	case "go":
		c.GoJSON, c.Log = true, "selected-go.jsonl"
	case "npx", "node":
		c.Log = "selected-typescript.log"
	case "pytest", "python3":
		c.Log = "selected-python.log"
	case "swift":
		c.Log = "selected-swift.log"
	default:
		c.Log = "selected-rust.log"
	}
	return c
}
