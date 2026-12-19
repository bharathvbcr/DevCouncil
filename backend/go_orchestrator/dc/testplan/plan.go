// Package testplan partitions DevMap-selected test paths into selective test
// runner invocations across Go, Rust, TypeScript, Python, and Swift.
//
// It is shared between DevCouncil's dctestselect CI selector and Manvi's PR
// review verification runner so both planes obey the same manifest resolution,
// read-only/offline flag hygiene, bare-executable argv[0], and fail-closed
// semantics without drifting apart.
package testplan

import (
	"encoding/json"
	"errors"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
)

// Supported language identifiers.
const (
	LangGo         = "go"
	LangRust       = "rust"
	LangTypeScript = "typescript"
	LangPython     = "python"
	LangSwift      = "swift"
)

// Supported runner identifiers.
const (
	RunnerGo     = "go"
	RunnerCargo  = "cargo"
	RunnerVitest = "vitest"
	RunnerJest   = "jest"
	RunnerNode   = "node"
	RunnerPytest = "pytest"
	RunnerSwift  = "swift"
)

// Options configures command generation for PlanTests.
type Options struct {
	// TempDir is the directory under which read-only/offline scratch paths
	// (such as Swift's --scratch-path) are placed. Defaults to os.TempDir().
	TempDir string
	// GoJSON appends -json to planned `go test` invocations.
	GoJSON bool
	// RustNoFailFast appends --no-fail-fast to planned `cargo test` invocations.
	RustNoFailFast bool
}

// Group is one planned test runner invocation in a single working directory.
type Group struct {
	Kind    string   // LangGo, LangRust, LangTypeScript, LangPython, or LangSwift
	Runner  string   // RunnerGo, RunnerCargo, RunnerVitest, RunnerJest, RunnerNode, RunnerPytest, or RunnerSwift
	WorkDir string   // repository-relative slash-separated directory ("." for repo root)
	Targets []string // sorted unique logical targets (Go pkg dirs, Rust crate names, rel test files, Swift test targets)
	Files   []string // sorted unique repository-relative test paths mapped into this group
	Argv    []string // command argv with a bare executable name in Argv[0]
	Env     []string // non-secret environment variables required for read-only/offline execution
}

// Plan is the deterministic partitioning of DevMap test paths into runner groups.
type Plan struct {
	Groups       []Group
	Unsupported  []string
	AllTestPaths []string
}

var langOrder = map[string]int{
	LangGo:         0,
	LangRust:       1,
	LangTypeScript: 2,
	LangPython:     3,
	LangSwift:      4,
}

// DetectLanguage returns the language kind for a repository-relative source or
// test path, or "" if the extension is not one of the five supported languages.
func DetectLanguage(rel string) string {
	p := normalizeRelPath(rel)
	if p == "" {
		return ""
	}
	lower := strings.ToLower(p)
	switch {
	case strings.HasSuffix(lower, ".go"):
		return LangGo
	case strings.HasSuffix(lower, ".rs"):
		return LangRust
	case strings.HasSuffix(lower, ".ts"),
		strings.HasSuffix(lower, ".tsx"),
		strings.HasSuffix(lower, ".mts"),
		strings.HasSuffix(lower, ".cts"):
		return LangTypeScript
	case strings.HasSuffix(lower, ".py"):
		return LangPython
	case strings.HasSuffix(lower, ".swift"):
		return LangSwift
	default:
		return ""
	}
}

// IsSupportedSourcePath reports whether rel has an extension handled by the
// multi-language planner (Go, Rust, TypeScript, Python, or Swift).
func IsSupportedSourcePath(rel string) bool {
	return DetectLanguage(rel) != ""
}

// IsTestPath reports whether rel matches the test-file naming or directory
// conventions for one of the five supported languages.
func IsTestPath(rel string) bool {
	p := normalizeRelPath(rel)
	if p == "" {
		return false
	}
	switch DetectLanguage(p) {
	case LangGo:
		return strings.HasSuffix(p, "_test.go")
	case LangRust:
		return strings.HasSuffix(p, ".rs")
	case LangTypeScript:
		return isTypeScriptTestPath(p)
	case LangPython:
		return isPythonTestPath(p)
	case LangSwift:
		return isSwiftTestPath(p)
	default:
		return false
	}
}

func isTypeScriptTestPath(p string) bool {
	lower := strings.ToLower(path.Base(p))
	for _, suf := range []string{
		".test.ts", ".spec.ts",
		".test.tsx", ".spec.tsx",
		".test.mts", ".spec.mts",
		".test.cts", ".spec.cts",
	} {
		if strings.HasSuffix(lower, suf) {
			return true
		}
	}
	return false
}

func isPythonTestPath(p string) bool {
	if !strings.HasSuffix(strings.ToLower(p), ".py") {
		return false
	}
	base := strings.ToLower(path.Base(p))
	if strings.HasPrefix(base, ".") {
		return false
	}
	if strings.HasPrefix(base, "test_") || strings.HasSuffix(base, "_test.py") || base == "conftest.py" {
		return true
	}
	return inDirSegment(p, "test", "tests")
}

func isSwiftTestPath(p string) bool {
	if !strings.HasSuffix(p, ".swift") {
		return false
	}
	base := path.Base(p)
	if strings.HasPrefix(base, ".") {
		return false
	}
	if strings.HasSuffix(base, "Tests.swift") {
		return true
	}
	return inDirSegment(p, "tests")
}

func inDirSegment(p string, wantLower ...string) bool {
	dir := path.Dir(p)
	if dir == "." || dir == "" {
		return false
	}
	for _, seg := range strings.Split(dir, "/") {
		low := strings.ToLower(seg)
		for _, w := range wantLower {
			if low == w {
				return true
			}
		}
	}
	return false
}

func normalizeRelPath(rel string) string {
	p := filepath.ToSlash(strings.TrimSpace(rel))
	p = strings.TrimPrefix(p, "./")
	if p == "" || strings.ContainsRune(p, 0) {
		return ""
	}
	if !filepath.IsLocal(filepath.FromSlash(p)) {
		return ""
	}
	return path.Clean(p)
}

type groupKey struct {
	kind    string
	runner  string
	workDir string
}

type groupBuilder struct {
	key     groupKey
	targets []string
	files   []string
}

func (g *groupBuilder) add(target, file string) {
	if target != "" && !slices.Contains(g.targets, target) {
		g.targets = append(g.targets, target)
	}
	if file != "" && !slices.Contains(g.files, file) {
		g.files = append(g.files, file)
	}
}

// PlanTests partitions DevMap-selected test paths under root into deterministic,
// read-only/offline-safe runner invocations across Go, Rust, TypeScript,
// Python, and Swift. Any path whose language, manifest, runner, or target
// cannot be resolved safely is placed in Plan.Unsupported (fail-closed).
func PlanTests(root string, testPaths []string, opts Options) Plan {
	plan := Plan{
		AllTestPaths: slices.Clone(testPaths),
	}
	builders := map[groupKey]*groupBuilder{}
	addTo := func(kind, runner, workDir, target, file string) {
		k := groupKey{kind: kind, runner: runner, workDir: workDir}
		b, ok := builders[k]
		if !ok {
			b = &groupBuilder{key: k}
			builders[k] = b
		}
		b.add(target, file)
	}
	addUnsupported := func(raw string) {
		if !slices.Contains(plan.Unsupported, raw) {
			plan.Unsupported = append(plan.Unsupported, raw)
		}
	}

	for _, raw := range testPaths {
		rel := normalizeRelPath(raw)
		if rel == "" || strings.TrimSpace(root) == "" {
			addUnsupported(raw)
			continue
		}
		switch {
		case strings.HasSuffix(rel, "_test.go"):
			modDir, pkgRel, ok := findGoModuleForTest(root, rel)
			if !ok {
				addUnsupported(raw)
				continue
			}
			addTo(LangGo, RunnerGo, modDir, pkgRel, rel)

		case strings.HasSuffix(rel, ".rs"):
			wsDir, crate, ok := findCargoCrateForTest(root, rel)
			if !ok {
				addUnsupported(raw)
				continue
			}
			addTo(LangRust, RunnerCargo, wsDir, crate, rel)

		case isTypeScriptTestPath(rel):
			pkgDir, runner, target, ok := findTypeScriptTestRunner(root, rel)
			if !ok {
				addUnsupported(raw)
				continue
			}
			addTo(LangTypeScript, runner, pkgDir, target, rel)

		case isPythonTestPath(rel):
			projDir, target, ok := findPythonTestProject(root, rel)
			if !ok {
				addUnsupported(raw)
				continue
			}
			addTo(LangPython, RunnerPytest, projDir, target, rel)

		case isSwiftTestPath(rel):
			pkgDir, target, ok := findSwiftTestTarget(root, rel)
			if !ok {
				addUnsupported(raw)
				continue
			}
			addTo(LangSwift, RunnerSwift, pkgDir, target, rel)

		default:
			addUnsupported(raw)
		}
	}

	keys := make([]groupKey, 0, len(builders))
	for k := range builders {
		keys = append(keys, k)
	}
	slices.SortFunc(keys, func(a, b groupKey) int {
		if oa, ob := langOrder[a.kind], langOrder[b.kind]; oa != ob {
			if oa < ob {
				return -1
			}
			return 1
		}
		if a.workDir != b.workDir {
			return strings.Compare(a.workDir, b.workDir)
		}
		return strings.Compare(a.runner, b.runner)
	})

	scratchBase := strings.TrimSpace(opts.TempDir)
	if scratchBase == "" {
		scratchBase = os.TempDir()
	}

	plan.Groups = make([]Group, 0, len(keys))
	for _, k := range keys {
		b := builders[k]
		slices.Sort(b.targets)
		slices.Sort(b.files)
		argv, env := buildCommand(k.kind, k.runner, b.targets, scratchBase, opts)
		plan.Groups = append(plan.Groups, Group{
			Kind:    k.kind,
			Runner:  k.runner,
			WorkDir: k.workDir,
			Targets: b.targets,
			Files:   b.files,
			Argv:    argv,
			Env:     env,
		})
	}
	slices.Sort(plan.Unsupported)
	return plan
}

// ValidateProjectForSource verifies that a non-test TypeScript, Python, or
// Swift source file belongs to a readable, recognized project manifest under
// root. It returns (workDir, "", true) on success, or ("", reason, false) when
// the caller must fail closed.
func ValidateProjectForSource(root, rel string) (workDir string, reason string, ok bool) {
	p := normalizeRelPath(rel)
	if p == "" {
		return "", rel + " is not a valid repository-relative path", false
	}
	if strings.TrimSpace(root) == "" {
		return "", p + " cannot be mapped without a repository root", false
	}
	switch DetectLanguage(p) {
	case LangTypeScript:
		pkgDir, runner, errReason := resolveTypeScriptManifest(root, p)
		if errReason != "" {
			return "", errReason, false
		}
		if runner == "" {
			return "", p + " has no recognized TypeScript test runner in package.json", false
		}
		return pkgDir, "", true
	case LangPython:
		projDir, errReason := resolvePythonManifest(root, p, false)
		if errReason != "" {
			return "", errReason, false
		}
		return projDir, "", true
	case LangSwift:
		pkgDir, _, errReason := resolveSwiftManifest(root, p)
		if errReason != "" {
			return "", errReason, false
		}
		return pkgDir, "", true
	default:
		return "", p + " is not a supported TypeScript, Python, or Swift source file", false
	}
}

func buildCommand(kind, runner string, targets []string, scratchBase string, opts Options) (argv []string, env []string) {
	switch kind {
	case LangGo:
		argv = []string{"go", "test", "-count=1"}
		if opts.GoJSON {
			argv = append(argv, "-json")
		}
		argv = append(argv, targets...)
		return argv, nil

	case LangRust:
		argv = []string{"cargo", "test", "--locked"}
		for _, c := range targets {
			argv = append(argv, "-p", c)
		}
		if opts.RustNoFailFast {
			argv = append(argv, "--no-fail-fast")
		}
		return argv, nil

	case LangTypeScript:
		switch runner {
		case RunnerVitest:
			argv = append([]string{"npx", "--no-install", "vitest", "run"}, targets...)
			return argv, nil
		case RunnerJest:
			argv = append([]string{"npx", "--no-install", "jest", "--no-cache", "--runTestsByPath"}, targets...)
			return argv, nil
		case RunnerNode:
			argv = append([]string{"node", "--test"}, targets...)
			return argv, nil
		}

	case LangPython:
		argv = append([]string{"pytest", "-p", "no:cacheprovider"}, targets...)
		return argv, []string{"PYTHONDONTWRITEBYTECODE=1"}

	case LangSwift:
		scratchPath := filepath.Join(scratchBase, "dc-swift-scratch")
		filter := buildSwiftFilter(targets)
		argv = []string{"swift", "test", "--scratch-path", scratchPath, "--filter", filter}
		return argv, nil
	}
	return nil, nil
}

func buildSwiftFilter(targets []string) string {
	if len(targets) == 1 {
		return targets[0]
	}
	escaped := make([]string, len(targets))
	for i, t := range targets {
		escaped[i] = regexp.QuoteMeta(t)
	}
	return "^(" + strings.Join(escaped, "|") + ")"
}

// --- Go manifest resolution ---

func findGoModuleForTest(root, rel string) (modDir string, pkgRel string, ok bool) {
	dir := filepath.ToSlash(filepath.Dir(rel))
	cur := dir
	for {
		candidate := filepath.Join(root, filepath.FromSlash(cur), "go.mod")
		if info, err := os.Stat(candidate); err == nil && !info.IsDir() {
			relPkg, relErr := relSlash(filepath.Join(root, filepath.FromSlash(cur)), filepath.Join(root, filepath.FromSlash(dir)))
			if relErr != nil {
				return "", "", false
			}
			if relPkg != "." && !strings.HasPrefix(relPkg, "./") {
				relPkg = "./" + relPkg
			}
			return cur, relPkg, true
		}
		next, more := parentDir(cur)
		if !more {
			break
		}
		cur = next
	}
	return "", "", false
}

// --- Rust manifest resolution ---

func findCargoCrateForTest(root, rel string) (wsDir string, crateName string, ok bool) {
	cur := filepath.ToSlash(filepath.Dir(rel))
	for {
		tomlPath := filepath.Join(root, filepath.FromSlash(cur), "Cargo.toml")
		data, err := os.ReadFile(tomlPath) //nolint:gosec // bounded to repo root via normalizeRelPath
		if err == nil {
			if name := ParseCargoPackageName(string(data)); name != "" {
				return cur, name, true
			}
		}
		next, more := parentDir(cur)
		if !more {
			break
		}
		cur = next
	}
	return "", "", false
}

// ParseCargoPackageName extracts [package].name from a Cargo.toml file,
// stripping inline TOML comments outside quotes.
func ParseCargoPackageName(tomlText string) string {
	inPkg := false
	for _, rawLine := range strings.Split(tomlText, "\n") {
		line := strings.TrimSpace(stripTOMLComment(rawLine))
		if line == "" {
			continue
		}
		if strings.HasPrefix(line, "[") {
			inPkg = line == "[package]"
			continue
		}
		if !inPkg {
			continue
		}
		k, v, ok := strings.Cut(line, "=")
		if !ok {
			continue
		}
		if strings.TrimSpace(k) == "name" {
			v = strings.TrimSpace(v)
			if len(v) >= 2 && ((v[0] == '"' && v[len(v)-1] == '"') || (v[0] == '\'' && v[len(v)-1] == '\'')) {
				return v[1 : len(v)-1]
			}
			return ""
		}
	}
	return ""
}

func stripTOMLComment(line string) string {
	var quote byte
	escaped := false
	for i := 0; i < len(line); i++ {
		c := line[i]
		if quote != 0 {
			if quote == '"' && c == '\\' && !escaped {
				escaped = true
				continue
			}
			if c == quote && !escaped {
				quote = 0
			}
			escaped = false
			continue
		}
		if c == '"' || c == '\'' {
			quote = c
			continue
		}
		if c == '#' {
			return line[:i]
		}
	}
	return line
}

// --- TypeScript manifest resolution ---

type packageJSON struct {
	Scripts         map[string]string `json:"scripts"`
	Dependencies    map[string]string `json:"dependencies"`
	DevDependencies map[string]string `json:"devDependencies"`
}

func findTypeScriptTestRunner(root, rel string) (pkgDir, runner, target string, ok bool) {
	pkgDir, runner, errReason := resolveTypeScriptManifest(root, rel)
	if errReason != "" || runner == "" {
		return "", "", "", false
	}
	relTarget, err := relSlash(filepath.Join(root, filepath.FromSlash(pkgDir)), filepath.Join(root, filepath.FromSlash(rel)))
	if err != nil || relTarget == "" {
		return "", "", "", false
	}
	return pkgDir, runner, relTarget, true
}

func resolveTypeScriptManifest(root, rel string) (pkgDir, runner, errReason string) {
	cur := filepath.ToSlash(filepath.Dir(rel))
	for {
		manifestPath := filepath.Join(root, filepath.FromSlash(cur), "package.json")
		data, err := os.ReadFile(manifestPath) //nolint:gosec // bounded to repo root via normalizeRelPath
		if err == nil {
			var pkg packageJSON
			if jsonErr := json.Unmarshal(data, &pkg); jsonErr != nil {
				return "", "", rel + ": invalid package.json in " + cur + ": " + jsonErr.Error()
			}
			r := detectTypeScriptRunner(pkg)
			if r == "" {
				return "", "", rel + ": package.json in " + cur + " has no recognized test runner (vitest, jest, or node --test)"
			}
			return cur, r, ""
		}
		if !errors.Is(err, os.ErrNotExist) {
			return "", "", rel + ": unreadable package.json in " + cur + ": " + err.Error()
		}
		next, more := parentDir(cur)
		if !more {
			break
		}
		cur = next
	}
	return "", "", rel + " has no enclosing package.json"
}

func detectTypeScriptRunner(pkg packageJSON) string {
	testScript := strings.TrimSpace(pkg.Scripts["test"])
	if testScript != "" {
		if scriptMentionsToken(testScript, "vitest") {
			return RunnerVitest
		}
		if scriptMentionsToken(testScript, "jest") {
			return RunnerJest
		}
		if scriptMentionsNodeTest(testScript) {
			return RunnerNode
		}
	}
	if hasDep(pkg, "vitest") {
		return RunnerVitest
	}
	if hasDep(pkg, "jest") || hasDep(pkg, "ts-jest") || hasDep(pkg, "@jest/core") {
		return RunnerJest
	}
	return ""
}

func hasDep(pkg packageJSON, name string) bool {
	if _, ok := pkg.DevDependencies[name]; ok {
		return true
	}
	if _, ok := pkg.Dependencies[name]; ok {
		return true
	}
	return false
}

func scriptMentionsToken(script, want string) bool {
	for _, field := range strings.Fields(script) {
		tok := strings.Trim(field, `"'()&;|`)
		if tok == want || strings.HasSuffix(tok, "/"+want) {
			return true
		}
	}
	return false
}

func scriptMentionsNodeTest(script string) bool {
	fields := strings.Fields(script)
	hasNode := false
	hasTestFlag := false
	for _, f := range fields {
		tok := strings.Trim(f, `"'()&;|`)
		if tok == "node" || strings.HasSuffix(tok, "/node") {
			hasNode = true
		}
		if tok == "--test" {
			hasTestFlag = true
		}
	}
	return hasNode && hasTestFlag
}

// --- Python manifest resolution ---

func findPythonTestProject(root, rel string) (projDir, target string, ok bool) {
	projDir, errReason := resolvePythonManifest(root, rel, true)
	if errReason != "" {
		return "", "", false
	}
	relTarget, err := relSlash(filepath.Join(root, filepath.FromSlash(projDir)), filepath.Join(root, filepath.FromSlash(rel)))
	if err != nil || relTarget == "" {
		return "", "", false
	}
	// Passing conftest.py directly to pytest collects zero tests (exit 5);
	// target its enclosing directory instead so pytest runs the tests it configures.
	if strings.EqualFold(path.Base(relTarget), "conftest.py") {
		relTarget = path.Dir(relTarget)
	}
	return projDir, relTarget, true
}

func resolvePythonManifest(root, rel string, allowRootFallback bool) (projDir, errReason string) {
	info, statErr := os.Stat(root)
	if statErr != nil || !info.IsDir() {
		return "", rel + ": repository root is unavailable"
	}
	cur := filepath.ToSlash(filepath.Dir(rel))
	for {
		for _, name := range []string{"pyproject.toml", "pytest.ini", "setup.cfg"} {
			candidate := filepath.Join(root, filepath.FromSlash(cur), name)
			_, err := os.ReadFile(candidate) //nolint:gosec // bounded to repo root via normalizeRelPath
			if err == nil {
				return cur, ""
			}
			if !errors.Is(err, os.ErrNotExist) {
				return "", rel + ": unreadable " + name + " in " + cur + ": " + err.Error()
			}
		}
		next, more := parentDir(cur)
		if !more {
			break
		}
		cur = next
	}
	if allowRootFallback {
		return ".", ""
	}
	return "", rel + " has no enclosing pyproject.toml, pytest.ini, or setup.cfg"
}

// --- Swift manifest resolution ---

type swiftTestTargetDecl struct {
	name string
	path string // slash-separated, relative to Package.swift dir
}

func findSwiftTestTarget(root, rel string) (pkgDir, target string, ok bool) {
	pkgDir, manifest, errReason := resolveSwiftManifest(root, rel)
	if errReason != "" {
		return "", "", false
	}
	relFromPkg, err := relSlash(filepath.Join(root, filepath.FromSlash(pkgDir)), filepath.Join(root, filepath.FromSlash(rel)))
	if err != nil || relFromPkg == "" {
		return "", "", false
	}
	target = resolveSwiftTargetName(manifest, relFromPkg)
	if target == "" {
		return "", "", false
	}
	return pkgDir, target, true
}

func resolveSwiftManifest(root, rel string) (pkgDir, manifestText, errReason string) {
	cur := filepath.ToSlash(filepath.Dir(rel))
	for {
		candidate := filepath.Join(root, filepath.FromSlash(cur), "Package.swift")
		data, err := os.ReadFile(candidate) //nolint:gosec // bounded to repo root via normalizeRelPath
		if err == nil {
			return cur, string(data), ""
		}
		if !errors.Is(err, os.ErrNotExist) {
			return "", "", rel + ": unreadable Package.swift in " + cur + ": " + err.Error()
		}
		next, more := parentDir(cur)
		if !more {
			break
		}
		cur = next
	}
	return "", "", rel + " has no enclosing Package.swift"
}

var (
	swiftNameArgRe = regexp.MustCompile(`\bname\s*:\s*"([^"]+)"`)
	swiftPathArgRe = regexp.MustCompile(`\bpath\s*:\s*"([^"]+)"`)
)

func resolveSwiftTargetName(manifestText, relFromPkg string) string {
	decls := parseSwiftTestTargets(manifestText)
	// 1. Prefer longest matching path among explicit .testTarget declarations.
	bestName := ""
	bestLen := -1
	for _, d := range decls {
		p := strings.TrimPrefix(path.Clean(filepath.ToSlash(d.path)), "./")
		if p == "." {
			continue
		}
		if relFromPkg == p || strings.HasPrefix(relFromPkg, p+"/") {
			if len(p) > bestLen {
				bestLen = len(p)
				bestName = d.name
			}
		}
	}
	if bestName != "" {
		return bestName
	}

	// 2. Fallback to standard SwiftPM directory layout: Tests/<TargetName>/...
	parts := strings.Split(relFromPkg, "/")
	if len(parts) >= 3 && parts[0] == "Tests" && parts[1] != "" && !strings.HasSuffix(parts[1], ".swift") {
		return parts[1]
	}

	// 3. If the file is directly under Tests/ and Package.swift declares
	// exactly one .testTarget, map to it.
	if len(parts) == 2 && parts[0] == "Tests" && len(decls) == 1 {
		return decls[0].name
	}
	return ""
}

func parseSwiftTestTargets(src string) []swiftTestTargetDecl {
	cleaned := stripSwiftComments(src)
	var out []swiftTestTargetDecl
	const marker = ".testTarget("
	pos := 0
	for {
		idx := strings.Index(cleaned[pos:], marker)
		if idx < 0 {
			break
		}
		start := pos + idx + len(marker)
		end := findMatchingParen(cleaned, start)
		if end < 0 {
			break
		}
		body := cleaned[start:end]
		if m := swiftNameArgRe.FindStringSubmatch(body); m != nil && m[1] != "" {
			decl := swiftTestTargetDecl{
				name: m[1],
				path: "Tests/" + m[1],
			}
			if pm := swiftPathArgRe.FindStringSubmatch(body); pm != nil && pm[1] != "" {
				decl.path = pm[1]
			}
			out = append(out, decl)
		}
		pos = end + 1
	}
	return out
}

func findMatchingParen(s string, start int) int {
	depth := 1
	inQuote := false
	escaped := false
	for i := start; i < len(s); i++ {
		c := s[i]
		if inQuote {
			if c == '\\' && !escaped {
				escaped = true
				continue
			}
			if c == '"' && !escaped {
				inQuote = false
			}
			escaped = false
			continue
		}
		switch c {
		case '"':
			inQuote = true
		case '(':
			depth++
		case ')':
			depth--
			if depth == 0 {
				return i
			}
		}
	}
	return -1
}

func stripSwiftComments(src string) string {
	var b strings.Builder
	b.Grow(len(src))
	inQuote := false
	escaped := false
	for i := 0; i < len(src); i++ {
		c := src[i]
		if inQuote {
			b.WriteByte(c)
			if c == '\\' && !escaped {
				escaped = true
				continue
			}
			if c == '"' && !escaped {
				inQuote = false
			}
			escaped = false
			continue
		}
		if c == '"' {
			inQuote = true
			b.WriteByte(c)
			continue
		}
		if c == '/' && i+1 < len(src) && src[i+1] == '/' {
			for i < len(src) && src[i] != '\n' {
				i++
			}
			if i < len(src) {
				b.WriteByte('\n')
			}
			continue
		}
		if c == '/' && i+1 < len(src) && src[i+1] == '*' {
			i += 2
			depth := 1
			for i < len(src) && depth > 0 {
				if src[i] == '/' && i+1 < len(src) && src[i+1] == '*' {
					depth++
					i += 2
					continue
				}
				if src[i] == '*' && i+1 < len(src) && src[i+1] == '/' {
					depth--
					i += 2
					continue
				}
				i++
			}
			i--
			continue
		}
		b.WriteByte(c)
	}
	return b.String()
}

// --- Path helpers ---

func parentDir(cur string) (string, bool) {
	if cur == "." || cur == "" {
		return "", false
	}
	parent := filepath.ToSlash(filepath.Dir(cur))
	if parent == cur {
		return "", false
	}
	return parent, true
}

func relSlash(base, target string) (string, error) {
	r, err := filepath.Rel(base, target)
	if err != nil {
		return "", err
	}
	return filepath.ToSlash(r), nil
}
