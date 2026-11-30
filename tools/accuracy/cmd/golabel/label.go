package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"go/ast"
	"go/token"
	"go/types"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"golang.org/x/tools/go/packages"
)

// language is the only language this oracle labels.
const language = "go"

// RecallLabel is one statically bound call site, or one function or method
// used as a value: the scorer counts it present when DevMap has a use edge
// from Caller to any id in Truth (`a|b`).
type RecallLabel struct {
	Language  string `json:"language"`
	Construct string `json:"construct"`
	Caller    string `json:"caller"`
	Name      string `json:"name"`
	Truth     string `json:"truth"`
	// Site is where the row is written, `<rel>:<start>-<end>`: 0-based byte
	// offsets into the original source file, end exclusive. A call's range is
	// the whole call expression (DevMap's ExtractedCall span and its ledger
	// site); a function or method value's range is the value expression.
	Site string `json:"site"`
	// Form is "call" for a call site and "value" for a function or method
	// used as a value (including a method expression that is not called):
	// per-site recall counts calls only.
	Form string `json:"form"`
	// iface is the callee's interface key, so its implementations join Truth
	// once every module is loaded (a later module can add one).
	iface string
}

// Use is one (caller, callee) pair go/types bound. Impls lists the in-repo
// implementations of Callee when it is an interface method.
type Use struct {
	Caller string   `json:"caller"`
	Callee string   `json:"callee"`
	Impls  []string `json:"impls"`
}

// Heritage is one type-to-type fact go/types states: Type embeds Base
// ("embeds", a struct field or an interface element written without a name),
// or Type's value or pointer method set implements the interface Base
// ("implements").
type Heritage struct {
	Type string `json:"type"`
	Base string `json:"base"`
	Kind string `json:"kind"`
}

// What this oracle judges, declared so the scorer widens its judged
// population for this oracle only: "calls" (call and reference edges to a
// function or method from a covered caller), "heritage" (Extends and
// Implements edges between two HeritageTypes) and "routes" (HandlesRoute
// edges, judged as a use from the function that registers the route).
var judges = []string{"calls", "heritage", "routes"}

// Oracle is what go/types bound, for every caller it read.
type Oracle struct {
	Language       string   `json:"language"`
	Judges         []string `json:"judges"`
	CoveredCallers []string `json:"covered_callers"`
	Uses           []Use    `json:"uses"`
	// HeritageTypes is every corpus type whose embeds and implementations
	// Heritage lists in full: package-level and not generic (types.Implements
	// is not asked of a generic type), named or an alias of a struct or
	// interface type. An alias's facts are its target's, named by the alias,
	// since DevMap binds an embedding written through it to the alias.
	HeritageTypes []string   `json:"heritage_types"`
	Heritage      []Heritage `json:"heritage"`
	// RouteUses is read by the routes family alone: for every function that
	// passes a function literal as an HTTP handler, the use of itself. The
	// literal is that function's code (DevMap folds a closure's body into the
	// function it is written in), so a route handled by the literal is
	// handled by the function. Calls are never judged against it, so a
	// function calling itself by a stray bare name stays wrong.
	RouteUses []RouteUse `json:"route_uses"`
}

// RouteUse is one routes-family use: Caller registers a route whose handler
// is Callee.
type RouteUse struct {
	Caller string `json:"caller"`
	Callee string `json:"callee"`
}

// DeadLabel is a hand-labelled dead row, merged verbatim.
type DeadLabel struct {
	Language  string `json:"language"`
	ID        string `json:"id"`
	TrulyDead bool   `json:"truly_dead"`
}

// Labels is the labels file the corpus runner reads.
type Labels struct {
	Recall []RecallLabel `json:"recall"`
	Oracle []Oracle      `json:"oracle"`
	Dead   []DeadLabel   `json:"dead"`
}

// Encode is the labels as indented JSON with a trailing newline, the same
// bytes for the same corpus.
func (l *Labels) Encode() ([]byte, error) {
	if l.Dead == nil {
		l.Dead = []DeadLabel{}
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetIndent("", "  ")
	enc.SetEscapeHTML(false)
	if err := enc.Encode(l); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

// maxReportedErrors bounds how many package errors a refusal lists.
const maxReportedErrors = 20

type useKey struct{ caller, callee string }

type labeller struct {
	root string
	fset *token.FileSet
	// seen holds every corpus file already walked: a test variant of a
	// package repeats its production files, and a file is labelled once.
	seen    map[string]bool
	covered map[string]bool
	// uses maps each bound pair to the interface key of its callee ("" for a
	// concrete function or method), resolved into impls at the end.
	uses   map[useKey]string
	impls  map[string]map[string]bool
	recall []RecallLabel
	// lineStarts holds each corpus file's line start offsets, for a site.
	lineStarts map[string][]int
	// siteErrs holds every row whose range could not be read; Label refuses.
	siteErrs []string
	// heritage holds every embeds/implements fact between heritageTypes.
	heritage      map[Heritage]bool
	heritageTypes map[string]bool
	// routeHosts holds every function that passes a function literal as an
	// HTTP handler (see Oracle.RouteUses).
	routeHosts map[string]bool
}

// Label loads every Go module under root with its tests and labels it.
func Label(root string) (*Labels, error) {
	abs, err := filepath.Abs(root)
	if err != nil {
		return nil, err
	}
	if abs, err = filepath.EvalSymlinks(abs); err != nil {
		return nil, err
	}
	modules, err := moduleDirs(abs)
	if err != nil {
		return nil, err
	}
	if len(modules) == 0 {
		return nil, fmt.Errorf("%s holds no go.mod outside vendor/ and testdata/", abs)
	}
	l := &labeller{
		root:          abs,
		seen:          map[string]bool{},
		covered:       map[string]bool{},
		uses:          map[useKey]string{},
		impls:         map[string]map[string]bool{},
		heritage:      map[Heritage]bool{},
		heritageTypes: map[string]bool{},
		routeHosts:    map[string]bool{},
		lineStarts:    map[string][]int{},
	}
	for _, dir := range modules {
		if err := l.loadModule(dir); err != nil {
			return nil, err
		}
	}
	if len(l.siteErrs) > 0 {
		shown := l.siteErrs
		if len(shown) > maxReportedErrors {
			shown = shown[:maxReportedErrors]
		}
		return nil, fmt.Errorf("%d recall row(s) have no source range; a row without its site is not labelled (first %d):\n  %s",
			len(l.siteErrs), len(shown), strings.Join(shown, "\n  "))
	}
	return l.labels(), nil
}

// moduleDirs is every directory under root holding a go.mod, skipping the
// trees `go` itself skips (vendor, testdata, dot and underscore directories).
func moduleDirs(root string) ([]string, error) {
	var dirs []string
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() {
			name := d.Name()
			if path != root && (name == "vendor" || name == "testdata" || name == "node_modules" ||
				strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_")) {
				return filepath.SkipDir
			}
			return nil
		}
		if d.Name() == "go.mod" {
			dirs = append(dirs, filepath.Dir(path))
		}
		return nil
	})
	sort.Strings(dirs)
	return dirs, err
}

func (l *labeller) loadModule(dir string) error {
	cfg := &packages.Config{
		Mode: packages.NeedName | packages.NeedFiles | packages.NeedCompiledGoFiles |
			packages.NeedSyntax | packages.NeedTypes | packages.NeedTypesInfo |
			packages.NeedImports | packages.NeedDeps | packages.NeedModule,
		Dir:   dir,
		Tests: true,
	}
	roots, err := packages.Load(cfg, "./...")
	if err != nil {
		return fmt.Errorf("%s: %w", dir, err)
	}
	var all []*packages.Package
	var errs []string
	packages.Visit(roots, nil, func(p *packages.Package) {
		all = append(all, p)
		for _, e := range p.Errors {
			errs = append(errs, e.Error())
		}
	})
	if len(errs) > 0 {
		shown := errs
		if len(shown) > maxReportedErrors {
			shown = shown[:maxReportedErrors]
		}
		return fmt.Errorf("%s: %d package error(s); a corpus that does not type-check is not labelled (first %d):\n  %s",
			dir, len(errs), len(shown), strings.Join(shown, "\n  "))
	}
	if len(roots) == 0 {
		return fmt.Errorf("%s: ./... matched no package", dir)
	}
	l.fset = roots[0].Fset
	l.indexImpls(all)

	// Production packages first, so a production file is walked with the
	// production package's type information, not a test variant's copy.
	sort.SliceStable(roots, func(i, j int) bool {
		vi, vj := isVariant(roots[i]), isVariant(roots[j])
		if vi != vj {
			return !vi
		}
		return roots[i].ID < roots[j].ID
	})
	for _, p := range roots {
		for _, f := range p.Syntax {
			rel, ok := l.rel(l.fset.Position(f.Package).Filename)
			if !ok || l.seen[rel] {
				continue
			}
			l.seen[rel] = true
			l.walkFile(p.TypesInfo, f, rel)
		}
	}
	return nil
}

// isVariant reports a test variant ("p [p.test]") or a generated test main.
func isVariant(p *packages.Package) bool {
	return strings.Contains(p.ID, " [") || strings.HasSuffix(p.ID, ".test")
}

// rel is filename relative to the corpus root in DevMap's form, or false for
// a file outside it or under vendor/.
func (l *labeller) rel(filename string) (string, bool) {
	if filename == "" {
		return "", false
	}
	rel, err := filepath.Rel(l.root, filename)
	if err != nil || filepath.IsAbs(rel) || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		return "", false
	}
	rel = filepath.ToSlash(rel)
	for _, seg := range strings.Split(rel, "/") {
		if seg == "vendor" {
			return "", false
		}
	}
	return rel, true
}

// funcID is DevMap's symbol id for fn (`<file>::<Recv.>Name`, a generic
// receiver named without its type arguments), and its interface key when fn
// is an interface method. False for a function declared outside the corpus or
// a method of an unnamed type.
func (l *labeller) funcID(fn *types.Func) (id, iface string, ok bool) {
	fn = fn.Origin()
	rel, ok := l.rel(l.fset.Position(fn.Pos()).Filename)
	if !ok {
		return "", "", false
	}
	name := fn.Name()
	sig, isSig := fn.Type().(*types.Signature)
	if !isSig {
		return "", "", false
	}
	if recv := sig.Recv(); recv != nil {
		t := types.Unalias(recv.Type())
		if ptr, isPtr := t.(*types.Pointer); isPtr {
			t = types.Unalias(ptr.Elem())
		}
		named, isNamed := t.(*types.Named)
		if !isNamed {
			return "", "", false
		}
		named = named.Origin()
		name = named.Obj().Name() + "." + name
		if types.IsInterface(named) {
			iface = ifaceKey(named, fn.Name())
		}
	}
	return rel + "::" + name, iface, true
}

// typeID is DevMap's symbol id for a package-level corpus type
// (`<file>::<Name>`), or false for a type declared outside the corpus.
func (l *labeller) typeID(named *types.Named) (string, bool) {
	named = named.Origin()
	rel, ok := l.rel(l.fset.Position(named.Obj().Pos()).Filename)
	if !ok {
		return "", false
	}
	return rel + "::" + named.Obj().Name(), true
}

// embeddedNamed is the named type an embedded field or interface element
// names, through a pointer and aliases; nil for anything else (a union, a
// type literal).
func embeddedNamed(t types.Type) *types.Named {
	t = types.Unalias(t)
	if ptr, ok := t.(*types.Pointer); ok {
		t = types.Unalias(ptr.Elem())
	}
	named, _ := t.(*types.Named)
	return named
}

// aliasID is DevMap's symbol id for a package-level, non-generic corpus alias
// (`type Client = grpc.ServerStreamingClient[Chunk]`), or false for any other
// type. Only the alias as written: through a pointer is the caller's job.
func (l *labeller) aliasID(t types.Type) (string, bool) {
	a, ok := t.(*types.Alias)
	if !ok || a.TypeParams().Len() > 0 || a.TypeArgs().Len() > 0 {
		return "", false
	}
	obj := a.Obj()
	if obj.Pkg() == nil || obj.Parent() != obj.Pkg().Scope() {
		return "", false
	}
	rel, ok := l.rel(l.fset.Position(obj.Pos()).Filename)
	if !ok {
		return "", false
	}
	return rel + "::" + obj.Name(), true
}

// indexEmbeds records every corpus type `t` (the type `id` names) embeds.
// An embedding written through a corpus alias embeds the alias too: DevMap
// binds `llmpb.LLMService_GenerateStreamClient` to the alias's declaration,
// which is the edge this fact judges.
func (l *labeller) indexEmbeds(t types.Type, id string) {
	var embedded []types.Type
	switch u := t.Underlying().(type) {
	case *types.Struct:
		for i := 0; i < u.NumFields(); i++ {
			if f := u.Field(i); f.Embedded() {
				embedded = append(embedded, f.Type())
			}
		}
	case *types.Interface:
		for i := 0; i < u.NumEmbeddeds(); i++ {
			embedded = append(embedded, u.EmbeddedType(i))
		}
	}
	for _, written := range embedded {
		if ptr, ok := written.(*types.Pointer); ok {
			written = ptr.Elem()
		}
		if aliasID, ok := l.aliasID(written); ok && aliasID != id {
			l.heritage[Heritage{Type: id, Base: aliasID, Kind: "embeds"}] = true
		}
		base := embeddedNamed(written)
		// A generic base is not a heritage type, so a fact naming it would
		// state what heritage_types says the oracle does not answer for.
		if base == nil || base.Origin().TypeParams().Len() > 0 {
			continue
		}
		if baseID, ok := l.typeID(base); ok && baseID != id {
			l.heritage[Heritage{Type: id, Base: baseID, Kind: "embeds"}] = true
		}
	}
}

// heritageEntry is one heritage type for the implements facts: a named
// type, or a corpus alias standing for the type it names.
type heritageEntry struct {
	t  types.Type
	id string
}

func ifaceKey(named *types.Named, method string) string {
	pkg := ""
	if named.Obj().Pkg() != nil {
		pkg = named.Obj().Pkg().Path()
	}
	return pkg + "." + named.Obj().Name() + "." + method
}

// indexImpls records, for every corpus interface method, the corpus methods
// that implement it: every non-generic corpus type whose value or pointer
// method set satisfies a non-generic corpus interface. Every package of the
// load takes part, test variants included (test doubles implement
// interfaces too); a pair whose objects come from different variants fails
// types.Implements and is found again through the production copies.
func (l *labeller) indexImpls(all []*packages.Package) {
	var ifaces, concretes []*types.Named
	var ifaceEntries, concreteEntries []heritageEntry
	seen := map[*types.Named]bool{}
	seenAlias := map[string]bool{}
	for _, p := range all {
		if p.Types == nil {
			continue
		}
		scope := p.Types.Scope()
		for _, name := range scope.Names() {
			tn, ok := scope.Lookup(name).(*types.TypeName)
			if !ok {
				continue
			}
			if tn.IsAlias() {
				// A corpus alias is a heritage type of its own: DevMap binds
				// an embedding written through it to the alias's declaration.
				// Its facts are its target's, named by the alias's id. Once
				// per id: a package and its test variant hold two copies.
				id, isCorpus := l.aliasID(tn.Type())
				if !isCorpus || seenAlias[id] {
					continue
				}
				target := types.Unalias(tn.Type())
				switch target.Underlying().(type) {
				case *types.Struct, *types.Interface:
				default:
					continue
				}
				seenAlias[id] = true
				l.heritageTypes[id] = true
				l.indexEmbeds(target, id)
				entry := heritageEntry{t: target, id: id}
				if it, isIface := target.Underlying().(*types.Interface); isIface {
					if it.NumMethods() > 0 {
						ifaceEntries = append(ifaceEntries, entry)
					}
				} else {
					concreteEntries = append(concreteEntries, entry)
				}
				continue
			}
			named, ok := tn.Type().(*types.Named)
			if !ok || seen[named] || named.TypeParams().Len() > 0 {
				continue
			}
			if _, in := l.rel(l.fset.Position(tn.Pos()).Filename); !in {
				continue
			}
			seen[named] = true
			id, hasID := l.typeID(named)
			if hasID {
				l.heritageTypes[id] = true
				l.indexEmbeds(named, id)
			}
			if it, isIface := named.Underlying().(*types.Interface); isIface {
				if it.NumMethods() > 0 {
					ifaces = append(ifaces, named)
					if hasID {
						ifaceEntries = append(ifaceEntries, heritageEntry{t: named, id: id})
					}
				}
			} else {
				concretes = append(concretes, named)
				if hasID {
					concreteEntries = append(concreteEntries, heritageEntry{t: named, id: id})
				}
			}
		}
	}
	// Implements facts, between every heritage type and every interface
	// heritage type, aliases included. An interface whose method set covers
	// another's implements it too (DevMap reports an embedded interface as
	// Implements). Compared by id and by identity: a package and its test
	// variant hold two copies of one type, an alias is its target, and a
	// type is never its own supertype.
	for _, iface := range ifaceEntries {
		it := iface.t.Underlying().(*types.Interface)
		for _, other := range ifaceEntries {
			if other.id != iface.id && !types.Identical(other.t, iface.t) && types.Implements(other.t, it) {
				l.heritage[Heritage{Type: other.id, Base: iface.id, Kind: "implements"}] = true
			}
		}
		for _, c := range concreteEntries {
			if !types.Implements(c.t, it) && !types.Implements(types.NewPointer(c.t), it) {
				continue
			}
			l.heritage[Heritage{Type: c.id, Base: iface.id, Kind: "implements"}] = true
		}
	}
	// The implementations an interface-dispatch recall row accepts: named
	// corpus types only. An interface is never an implementation an
	// interface-dispatch call can reach, so impls does not list it.
	for _, iface := range ifaces {
		it := iface.Underlying().(*types.Interface)
		for _, c := range concretes {
			ptr := types.NewPointer(c)
			if !types.Implements(c, it) && !types.Implements(ptr, it) {
				continue
			}
			for i := 0; i < it.NumMethods(); i++ {
				m := it.Method(i)
				_, key, ok := l.funcID(m)
				if !ok || key == "" {
					continue
				}
				obj, _, _ := types.LookupFieldOrMethod(ptr, false, m.Pkg(), m.Name())
				impl, isFunc := obj.(*types.Func)
				if !isFunc {
					continue
				}
				id, implIface, ok := l.funcID(impl)
				if !ok || implIface != "" {
					continue
				}
				if l.impls[key] == nil {
					l.impls[key] = map[string]bool{}
				}
				l.impls[key][id] = true
			}
		}
	}
}

func (l *labeller) walkFile(info *types.Info, f *ast.File, rel string) {
	l.covered[rel] = true
	for _, decl := range f.Decls {
		switch d := decl.(type) {
		case *ast.FuncDecl:
			fn, ok := info.Defs[d.Name].(*types.Func)
			if !ok {
				continue
			}
			caller, _, ok := l.funcID(fn)
			if !ok {
				continue
			}
			l.covered[caller] = true
			var recv *types.Var
			if d.Recv != nil && len(d.Recv.List) > 0 && len(d.Recv.List[0].Names) > 0 {
				recv, _ = info.Defs[d.Recv.List[0].Names[0]].(*types.Var)
			}
			l.walk(info, d, caller, recv)
		case *ast.GenDecl:
			// Package-level initializers belong to the file.
			l.walk(info, d, rel, nil)
		}
	}
}

// scope is what a walk knows about the variables of one top-level
// declaration: how each local was bound, and which are parameters.
type scope struct {
	info   *types.Info
	recv   *types.Var
	params map[*types.Var]bool
	bound  map[types.Object]string
}

func (l *labeller) walk(info *types.Info, root ast.Node, caller string, recv *types.Var) {
	s := &scope{info: info, recv: recv, params: map[*types.Var]bool{}, bound: map[types.Object]string{}}
	called := map[ast.Expr]bool{}
	selectorNames := map[*ast.Ident]bool{}
	ast.Inspect(root, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.FuncType:
			if n.Params != nil {
				for _, field := range n.Params.List {
					for _, name := range field.Names {
						if v, ok := info.Defs[name].(*types.Var); ok {
							s.params[v] = true
						}
					}
				}
			}
		case *ast.AssignStmt:
			if n.Tok == token.DEFINE {
				for i, lhs := range n.Lhs {
					if id, ok := lhs.(*ast.Ident); ok && info.Defs[id] != nil {
						s.bound[info.Defs[id]] = s.bindingKind(n.Rhs, len(n.Lhs), i)
					}
				}
			}
		case *ast.RangeStmt:
			if n.Tok == token.DEFINE {
				for _, e := range []ast.Expr{n.Key, n.Value} {
					if id, ok := e.(*ast.Ident); ok && info.Defs[id] != nil {
						s.bound[info.Defs[id]] = "range var"
					}
				}
			}
		case *ast.ValueSpec:
			for i, id := range n.Names {
				obj := info.Defs[id]
				if obj == nil {
					continue
				}
				if len(n.Values) == 0 {
					s.bound[obj] = declaredKind(n.Type)
				} else {
					s.bound[obj] = s.bindingKind(n.Values, len(n.Names), i)
				}
			}
		case *ast.TypeSwitchStmt:
			for _, stmt := range n.Body.List {
				if obj := info.Implicits[stmt]; obj != nil {
					s.bound[obj] = "type switch"
				}
			}
		case *ast.CallExpr:
			called[calleeExpr(info, n.Fun)] = true
		case *ast.SelectorExpr:
			selectorNames[n.Sel] = true
		}
		return true
	})

	ast.Inspect(root, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.Ident:
			if fn, ok := info.Uses[n].(*types.Func); ok {
				l.use(caller, fn)
				if !selectorNames[n] && !called[n] {
					l.site(n, caller, "func value", n.Name, fn)
				}
			}
		case *ast.SelectorExpr:
			if called[n] {
				return true
			}
			if sel := info.Selections[n]; sel != nil {
				fn, ok := sel.Obj().(*types.Func)
				if !ok {
					return true
				}
				switch sel.Kind() {
				case types.MethodVal:
					l.site(n, caller, "method value", n.Sel.Name, fn)
				case types.MethodExpr:
					l.site(n, caller, "method expression", n.Sel.Name, fn)
				}
			} else if fn, ok := info.Uses[n.Sel].(*types.Func); ok {
				l.site(n, caller, "func value", n.Sel.Name, fn)
			}
		case *ast.CallExpr:
			// A function literal handed over as an HTTP handler is this
			// function's code serving a route. The file (a package-level
			// registration) is no function and hosts nothing.
			if strings.Contains(caller, "::") {
				for i, arg := range n.Args {
					if lit, ok := ast.Unparen(arg).(*ast.FuncLit); ok && httpHandlerArg(info, n, i, lit) {
						l.routeHosts[caller] = true
					}
				}
			}
			switch fe := calleeExpr(info, n.Fun).(type) {
			case *ast.Ident:
				if fn, ok := info.Uses[fe].(*types.Func); ok {
					l.site(n, caller, "bare same-package", fe.Name, fn)
				}
			case *ast.SelectorExpr:
				if sel := info.Selections[fe]; sel != nil {
					fn, ok := sel.Obj().(*types.Func)
					if !ok {
						return true
					}
					switch sel.Kind() {
					case types.MethodVal:
						l.site(n, caller, s.receiverKind(sel, fe.X), fe.Sel.Name, fn)
					case types.MethodExpr:
						l.site(n, caller, "method expression", fe.Sel.Name, fn)
					}
				} else if fn, ok := info.Uses[fe.Sel].(*types.Func); ok {
					l.site(n, caller, "package-qualified", fe.Sel.Name, fn)
				}
			}
		}
		return true
	})
}

// httpHandlerArg reports whether lit, argument i of call, is an HTTP handler:
// its own signature is net/http's func(http.ResponseWriter, *http.Request),
// or the parameter it is passed to has a named type called HandlerFunc
// (net/http's, gin's, echo's). A literal passed anywhere else (sort.Slice's
// less, a goroutine body) is not one.
func httpHandlerArg(info *types.Info, call *ast.CallExpr, i int, lit *ast.FuncLit) bool {
	if sig, ok := info.TypeOf(lit).(*types.Signature); ok && isNetHTTPHandler(sig) {
		return true
	}
	fn := info.TypeOf(call.Fun)
	if fn == nil {
		return false
	}
	sig, ok := fn.Underlying().(*types.Signature)
	if !ok || sig.Params().Len() == 0 {
		return false
	}
	var param types.Type
	switch last := sig.Params().Len() - 1; {
	case sig.Variadic() && i >= last:
		slice, ok := sig.Params().At(last).Type().(*types.Slice)
		if !ok {
			return false
		}
		param = slice.Elem()
	case i <= last:
		param = sig.Params().At(i).Type()
	default:
		return false
	}
	named, ok := types.Unalias(param).(*types.Named)
	return ok && named.Obj().Name() == "HandlerFunc"
}

// isNetHTTPHandler reports whether sig is func(http.ResponseWriter, *http.Request).
func isNetHTTPHandler(sig *types.Signature) bool {
	if sig.Params().Len() != 2 || sig.Results().Len() != 0 {
		return false
	}
	isHTTP := func(t types.Type, name string) bool {
		named, ok := types.Unalias(t).(*types.Named)
		return ok && named.Obj().Pkg() != nil && named.Obj().Pkg().Path() == "net/http" && named.Obj().Name() == name
	}
	ptr, ok := sig.Params().At(1).Type().(*types.Pointer)
	return isHTTP(sig.Params().At(0).Type(), "ResponseWriter") && ok && isHTTP(ptr.Elem(), "Request")
}

// use records that caller binds fn, when fn is a corpus function or method.
func (l *labeller) use(caller string, fn *types.Func) {
	if id, iface, ok := l.funcID(fn); ok {
		l.uses[useKey{caller, id}] = iface
	}
}

// site records one recall row, when fn is a corpus function or method. An
// interface method's row is satisfied by an edge to the method or to any of
// its implementations, and is reported under "interface dispatch". node is
// the call expression, or the value expression for a function used as a value.
func (l *labeller) site(node ast.Node, caller, construct, name string, fn *types.Func) {
	id, iface, ok := l.funcID(fn)
	if !ok {
		return
	}
	site, err := l.siteOf(node)
	if err != nil {
		l.siteErrs = append(l.siteErrs, fmt.Sprintf("%s: %s %s: %v", caller, construct, name, err))
		return
	}
	form := "value"
	if _, ok := node.(*ast.CallExpr); ok {
		form = "call"
	}
	if iface != "" && construct != "method expression" && construct != "promoted" {
		construct = "interface dispatch"
	}
	l.recall = append(l.recall, RecallLabel{
		Language:  language,
		Construct: construct,
		Caller:    caller,
		Name:      name,
		Truth:     id,
		Site:      site,
		Form:      form,
		iface:     iface,
	})
}

// siteOf is node's byte range in its original source file. Positions are read
// through //line directives, so a cgo file's call (type-checked in cgo's
// rewrite) lands on the bytes written in the .go file, and the range is
// checked to stay on lines of that file.
func (l *labeller) siteOf(node ast.Node) (string, error) {
	start := l.fset.Position(node.Pos())
	end := l.fset.Position(node.End())
	if start.Filename != end.Filename {
		return "", fmt.Errorf("starts in %s and ends in %s", start.Filename, end.Filename)
	}
	rel, ok := l.rel(start.Filename)
	if !ok {
		return "", fmt.Errorf("%s is outside the corpus", start.Filename)
	}
	lines, err := l.lines(rel, start.Filename)
	if err != nil {
		return "", err
	}
	offset := func(p token.Position) (int, error) {
		if p.Line < 1 || p.Line > len(lines) || p.Column < 1 {
			return 0, fmt.Errorf("position %d:%d is not in %s", p.Line, p.Column, rel)
		}
		return lines[p.Line-1] + p.Column - 1, nil
	}
	from, err := offset(start)
	if err != nil {
		return "", err
	}
	to, err := offset(end)
	if err != nil {
		return "", err
	}
	if to <= from {
		return "", fmt.Errorf("empty range %d-%d in %s", from, to, rel)
	}
	return fmt.Sprintf("%s:%d-%d", rel, from, to), nil
}

// lines is the start offset of each line of a corpus file, read once.
func (l *labeller) lines(rel, filename string) ([]int, error) {
	if starts, ok := l.lineStarts[rel]; ok {
		return starts, nil
	}
	src, err := os.ReadFile(filename)
	if err != nil {
		return nil, err
	}
	starts := []int{0}
	for i, b := range src {
		if b == '\n' {
			starts = append(starts, i+1)
		}
	}
	// One past the last byte is a valid end position.
	starts = append(starts, len(src)+1)
	l.lineStarts[rel] = starts
	return starts, nil
}

// calleeExpr is the expression a call names: parentheses and the explicit
// instantiation of a generic function (`F[int]`) removed.
func calleeExpr(info *types.Info, fun ast.Expr) ast.Expr {
	for {
		fun = ast.Unparen(fun)
		var x ast.Expr
		switch e := fun.(type) {
		case *ast.IndexExpr:
			x = e.X
		case *ast.IndexListExpr:
			x = e.X
		default:
			return fun
		}
		if !namesFunc(info, x) {
			return fun
		}
		fun = x
	}
}

func namesFunc(info *types.Info, e ast.Expr) bool {
	switch e := ast.Unparen(e).(type) {
	case *ast.Ident:
		_, ok := info.Uses[e].(*types.Func)
		return ok
	case *ast.SelectorExpr:
		if sel := info.Selections[e]; sel != nil {
			_, ok := sel.Obj().(*types.Func)
			return ok
		}
		_, ok := info.Uses[e.Sel].(*types.Func)
		return ok
	}
	return false
}

// receiverKind is the audit's construct for a method call on x.
func (s *scope) receiverKind(sel *types.Selection, x ast.Expr) string {
	if len(sel.Index()) > 1 {
		return "promoted"
	}
	recv := sel.Recv()
	if types.IsInterface(recv) {
		return "interface dispatch"
	}
	t := types.Unalias(recv)
	if ptr, ok := t.(*types.Pointer); ok {
		t = types.Unalias(ptr.Elem())
	}
	if named, ok := t.(*types.Named); ok && named.TypeArgs().Len() > 0 {
		return "generic type"
	}
	switch x := ast.Unparen(x).(type) {
	case *ast.Ident:
		v, ok := s.info.Uses[x].(*types.Var)
		if !ok {
			return "other receiver"
		}
		if v == s.recv {
			return "own receiver"
		}
		if kind, ok := s.bound[v]; ok {
			return kind
		}
		if v.Pkg() != nil && v.Parent() == v.Pkg().Scope() {
			return "package var"
		}
		if s.params[v] {
			return "param receiver"
		}
		return "other receiver"
	case *ast.SelectorExpr:
		if fs := s.info.Selections[x]; fs != nil && fs.Kind() == types.FieldVal {
			return "field"
		}
		return "package var"
	case *ast.CallExpr:
		return "chain"
	case *ast.IndexExpr, *ast.IndexListExpr:
		return "element"
	case *ast.CompositeLit:
		return "composite literal"
	case *ast.UnaryExpr:
		if _, ok := ast.Unparen(x.X).(*ast.CompositeLit); ok {
			return "composite literal"
		}
	case *ast.TypeAssertExpr:
		return "type assertion"
	case *ast.StarExpr:
		return "dereference"
	}
	return "other receiver"
}

// bindingKind is how the i-th of n names was bound by rhs.
func (s *scope) bindingKind(rhs []ast.Expr, n, i int) string {
	if len(rhs) == 1 && n > 1 {
		return "multi-value binding"
	}
	if len(rhs) != n {
		return "other binding"
	}
	switch e := ast.Unparen(rhs[i]).(type) {
	case *ast.CompositeLit:
		return "composite binding"
	case *ast.UnaryExpr:
		if _, ok := ast.Unparen(e.X).(*ast.CompositeLit); ok {
			return "composite binding"
		}
	case *ast.CallExpr:
		if sel, ok := calleeExpr(s.info, e.Fun).(*ast.SelectorExpr); ok {
			if ms := s.info.Selections[sel]; ms != nil && ms.Kind() == types.MethodVal {
				return "method-result binding"
			}
		}
		return "call-result binding"
	case *ast.Ident, *ast.SelectorExpr:
		return "copy binding"
	case *ast.TypeAssertExpr:
		return "type-assertion binding"
	case *ast.IndexExpr:
		return "element binding"
	}
	return "other binding"
}

// declaredKind is the construct for `var x T` with no value: "var x pkg.T"
// when the type is qualified by another package, "var x T" otherwise.
func declaredKind(t ast.Expr) string {
	for {
		switch e := t.(type) {
		case *ast.StarExpr:
			t = e.X
			continue
		case *ast.IndexExpr:
			t = e.X
			continue
		case *ast.IndexListExpr:
			t = e.X
			continue
		case *ast.SelectorExpr:
			return "var x pkg.T"
		}
		return "var x T"
	}
}

func sortedKeys(set map[string]bool) []string {
	out := make([]string, 0, len(set))
	for k := range set {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

func (l *labeller) labels() *Labels {
	for i, r := range l.recall {
		if r.iface != "" {
			l.recall[i].Truth = strings.Join(append([]string{r.Truth}, sortedKeys(l.impls[r.iface])...), "|")
		}
	}
	sort.SliceStable(l.recall, func(i, j int) bool {
		a, b := l.recall[i], l.recall[j]
		if a.Caller != b.Caller {
			return a.Caller < b.Caller
		}
		if a.Truth != b.Truth {
			return a.Truth < b.Truth
		}
		if a.Name != b.Name {
			return a.Name < b.Name
		}
		return a.Construct < b.Construct
	})
	uses := make([]Use, 0, len(l.uses))
	for k, iface := range l.uses {
		impls := []string{}
		if iface != "" {
			impls = sortedKeys(l.impls[iface])
		}
		uses = append(uses, Use{Caller: k.caller, Callee: k.callee, Impls: impls})
	}
	sort.Slice(uses, func(i, j int) bool {
		if uses[i].Caller != uses[j].Caller {
			return uses[i].Caller < uses[j].Caller
		}
		return uses[i].Callee < uses[j].Callee
	})
	recall := l.recall
	if recall == nil {
		recall = []RecallLabel{}
	}
	heritage := make([]Heritage, 0, len(l.heritage))
	for h := range l.heritage {
		heritage = append(heritage, h)
	}
	sort.Slice(heritage, func(i, j int) bool {
		a, b := heritage[i], heritage[j]
		if a.Type != b.Type {
			return a.Type < b.Type
		}
		if a.Base != b.Base {
			return a.Base < b.Base
		}
		return a.Kind < b.Kind
	})
	routeUses := []RouteUse{}
	for _, host := range sortedKeys(l.routeHosts) {
		routeUses = append(routeUses, RouteUse{Caller: host, Callee: host})
	}
	return &Labels{
		Recall: recall,
		Oracle: []Oracle{{
			Language:       language,
			Judges:         judges,
			CoveredCallers: sortedKeys(l.covered),
			Uses:           uses,
			HeritageTypes:  sortedKeys(l.heritageTypes),
			Heritage:       heritage,
			RouteUses:      routeUses,
		}},
	}
}
