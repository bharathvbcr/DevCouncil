package slice

import (
	"fmt"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// EstimateTokens returns a deterministic, pure-Go token count estimate for
// English/code text (~4 bytes per token with a small whitespace-aware floor).
func EstimateTokens(text string) int {
	if text == "" {
		return 0
	}
	byChars := (len(text) + 3) / 4
	words := len(strings.Fields(text))
	if words > byChars {
		return words
	}
	return byChars
}

// IsSafeRepoPath returns true iff p is a valid normalized repository-relative
// path that does not match policy.SecretPathSpelling.
func IsSafeRepoPath(p string) bool {
	if err := gitrev.CheckRepoPath(p); err != nil {
		return false
	}
	return !policy.SecretPathSpelling(p)
}

// BuildStructuralIndex executes Stage 1: converts a DevMap Blast graph and
// diff metadata into a compact, deterministic StructuralIndex. Paths that fail
// gitrev.CheckRepoPath are rejected, and paths matching
// policy.SecretPathSpelling are redacted before any content is inspected.
func BuildStructuralIndex(in IndexInput) StructuralIndex {
	idx := StructuralIndex{
		BaseSHA: in.BaseSHA,
		HeadSHA: in.HeadSHA,
	}

	fileMap := make(map[string]*IndexedFile)
	sensitiveSet := make(map[string]struct{})
	redactedSet := make(map[string]struct{})
	unattribPaths := make(map[string]struct{})

	recordRedacted := func(p string) {
		if p != "" {
			redactedSet[p] = struct{}{}
		}
	}

	ensureFile := func(p, status, renamedFrom string) *IndexedFile {
		if err := gitrev.CheckRepoPath(p); err != nil {
			return nil
		}
		if policy.SecretPathSpelling(p) {
			recordRedacted(p)
			return nil
		}
		f, ok := fileMap[p]
		if !ok {
			if status == "" {
				status = "modified"
			}
			f = &IndexedFile{
				Path:        p,
				Status:      status,
				RenamedFrom: renamedFrom,
			}
			fileMap[p] = f
		} else {
			if f.Status == "" && status != "" {
				f.Status = status
			}
			if f.RenamedFrom == "" && renamedFrom != "" {
				f.RenamedFrom = renamedFrom
			}
		}
		return f
	}

	for _, p := range in.ChangedFiles {
		ensureFile(p, "modified", "")
	}
	for _, p := range in.SensitiveFiles {
		if f := ensureFile(p, "modified", ""); f != nil {
			f.Sensitive = true
			sensitiveSet[p] = struct{}{}
		}
	}

	if in.Blast != nil {
		idx.BlastAvailable = true
		idx.Complete = in.Blast.Complete && in.Blast.Truncation == nil
		for _, cf := range in.Blast.ChangedFiles {
			ensureFile(cf.Path, cf.Status, cf.RenamedFrom)
		}

		for _, s := range in.Blast.Seeds {
			if err := gitrev.CheckRepoPath(s.FilePath); err != nil {
				continue
			}
			if policy.SecretPathSpelling(s.FilePath) {
				recordRedacted(s.FilePath)
				continue
			}
			ensureFile(s.FilePath, "modified", "")
			meta := lookupSymbolMeta(in.SymbolMeta, s.FilePath, s.QualifiedName)
			tags := classifyTags(s.FilePath, s.QualifiedName, meta.Signature, meta.Boundaries, in.RiskTags[s.FilePath])
			idx.Seeds = append(idx.Seeds, IndexedSymbol{
				FilePath:      s.FilePath,
				QualifiedName: s.QualifiedName,
				StartLine:     s.StartLine,
				EndLine:       s.EndLine,
				Signature:     strings.TrimSpace(meta.Signature),
				Tags:          tags,
				Snippet:       meta.Snippet,
			})
		}

		for _, imp := range in.Blast.Impacted {
			if err := gitrev.CheckRepoPath(imp.FilePath); err != nil {
				continue
			}
			if policy.SecretPathSpelling(imp.FilePath) {
				recordRedacted(imp.FilePath)
				continue
			}
			meta := lookupSymbolMeta(in.SymbolMeta, imp.FilePath, imp.QualifiedName)
			tags := classifyTags(imp.FilePath, imp.QualifiedName, meta.Signature, meta.Boundaries, in.RiskTags[imp.FilePath])
			idx.Impacted = append(idx.Impacted, IndexedCaller{
				Distance:      imp.Distance,
				FilePath:      imp.FilePath,
				QualifiedName: imp.QualifiedName,
				Signature:     strings.TrimSpace(meta.Signature),
				Tags:          tags,
				Snippet:       meta.Snippet,
			})
		}

		seenTests := make(map[string]int)
		for _, t := range in.Blast.Tests {
			if err := gitrev.CheckRepoPath(t.Path); err != nil {
				continue
			}
			if policy.SecretPathSpelling(t.Path) {
				recordRedacted(t.Path)
				continue
			}
			if prev, ok := seenTests[t.Path]; !ok || t.Distance < prev {
				seenTests[t.Path] = t.Distance
			}
		}
		for p, d := range seenTests {
			idx.Tests = append(idx.Tests, IndexedTest{Distance: d, Path: p})
		}

		for _, u := range in.Blast.Unattributed {
			if err := gitrev.CheckRepoPath(u.Path); err != nil {
				continue
			}
			if policy.SecretPathSpelling(u.Path) {
				recordRedacted(u.Path)
				continue
			}
			if f := ensureFile(u.Path, "modified", ""); f != nil {
				f.Unattributed = true
			}
			unattribPaths[u.Path] = struct{}{}
			idx.Unattributed = append(idx.Unattributed, UnattributedEntry{
				Path:          u.Path,
				Reason:        u.Reason,
				NearestSymbol: u.NearestSymbol,
			})
		}

		seenUnavail := make(map[string]struct{})
		for _, u := range in.Blast.Unavailable {
			if u.Kind == "" {
				continue
			}
			if _, dup := seenUnavail[u.Kind]; !dup {
				seenUnavail[u.Kind] = struct{}{}
				idx.Unavailable = append(idx.Unavailable, u.Kind)
			}
		}
		if in.Blast.Truncation != nil {
			idx.Unavailable = append(idx.Unavailable, string(devmap.BlastSignalKindResultTruncated))
		}
	}

	// Finalize files: attach sensitive markers, risk tags, and domain tags.
	for p, f := range fileMap {
		if verify.IsSensitivePRPath(p) {
			f.Sensitive = true
			sensitiveSet[p] = struct{}{}
		}
		if _, ok := unattribPaths[p]; ok {
			f.Unattributed = true
		}
		if rt := dedupeSorted(in.RiskTags[p]); len(rt) > 0 {
			f.RiskTags = rt
		}
		f.Tags = classifyTags(p, "", "", nil, f.RiskTags)
		if f.Sensitive {
			f.Tags = appendUniqueSorted(f.Tags, TagSensitive, TagSecurityBoundary)
		}
		idx.Files = append(idx.Files, *f)
	}

	// Deterministic sorting across all collections.
	sort.Slice(idx.Files, func(i, j int) bool { return idx.Files[i].Path < idx.Files[j].Path })
	sort.Slice(idx.Seeds, func(i, j int) bool {
		if idx.Seeds[i].FilePath != idx.Seeds[j].FilePath {
			return idx.Seeds[i].FilePath < idx.Seeds[j].FilePath
		}
		if idx.Seeds[i].StartLine != idx.Seeds[j].StartLine {
			return idx.Seeds[i].StartLine < idx.Seeds[j].StartLine
		}
		return idx.Seeds[i].QualifiedName < idx.Seeds[j].QualifiedName
	})
	sort.Slice(idx.Impacted, func(i, j int) bool {
		if idx.Impacted[i].Distance != idx.Impacted[j].Distance {
			return idx.Impacted[i].Distance < idx.Impacted[j].Distance
		}
		if idx.Impacted[i].FilePath != idx.Impacted[j].FilePath {
			return idx.Impacted[i].FilePath < idx.Impacted[j].FilePath
		}
		return idx.Impacted[i].QualifiedName < idx.Impacted[j].QualifiedName
	})
	sort.Slice(idx.Tests, func(i, j int) bool {
		if idx.Tests[i].Distance != idx.Tests[j].Distance {
			return idx.Tests[i].Distance < idx.Tests[j].Distance
		}
		return idx.Tests[i].Path < idx.Tests[j].Path
	})
	sort.Slice(idx.Unattributed, func(i, j int) bool {
		if idx.Unattributed[i].Path != idx.Unattributed[j].Path {
			return idx.Unattributed[i].Path < idx.Unattributed[j].Path
		}
		return idx.Unattributed[i].Reason < idx.Unattributed[j].Reason
	})
	for p := range sensitiveSet {
		idx.SensitiveFiles = append(idx.SensitiveFiles, p)
	}
	sort.Strings(idx.SensitiveFiles)
	for p := range redactedSet {
		idx.RedactedFiles = append(idx.RedactedFiles, p)
	}
	sort.Strings(idx.RedactedFiles)
	sort.Strings(idx.Unavailable)

	return idx
}

// Render formats the Stage 1 structural index compactly and deterministically,
// staying within maxTokens (DefaultMaxIndexTokens if <= 0). It always preserves
// every changed file, unattributed marker, sensitive marker, and blast distance
// summary while compacting verbose symbol lists if the PR is very large.
func (idx StructuralIndex) Render(maxTokens int) string {
	if maxTokens <= 0 {
		maxTokens = DefaultMaxIndexTokens
	}

	// Try full rendering first, then progressively compact symbol detail if needed.
	for _, level := range []int{0, 1, 2} {
		out := idx.renderAtCompaction(level)
		if EstimateTokens(out) <= maxTokens {
			return out
		}
	}
	out := idx.renderAtCompaction(2)
	return truncateToTokens(out, maxTokens)
}

func (idx StructuralIndex) renderAtCompaction(level int) string {
	var b strings.Builder
	b.WriteString("=== Stage 1: DevMap Structural Index ===\n")
	if idx.BaseSHA != "" && idx.HeadSHA != "" {
		fmt.Fprintf(&b, "range=%s..%s ", shortSHA(idx.BaseSHA), shortSHA(idx.HeadSHA))
	}
	fmt.Fprintf(&b, "blast=%t complete=%t files=%d seeds=%d impacted=%d tests=%d unattributed=%d sensitive=%d",
		idx.BlastAvailable, idx.Complete, len(idx.Files), len(idx.Seeds), len(idx.Impacted), len(idx.Tests), len(idx.Unattributed), len(idx.SensitiveFiles))
	if len(idx.RedactedFiles) > 0 {
		fmt.Fprintf(&b, " redacted_secrets=%d", len(idx.RedactedFiles))
	}
	b.WriteByte('\n')

	if len(idx.Unavailable) > 0 {
		fmt.Fprintf(&b, "limits: %s\n", strings.Join(idx.Unavailable, ","))
	}

	// Changed files (always listed).
	b.WriteString("files:\n")
	for _, f := range idx.Files {
		var flags []string
		if f.Sensitive {
			flags = append(flags, "SENSITIVE")
		}
		if f.Unattributed {
			flags = append(flags, "UNATTRIBUTED")
		}
		if level == 0 {
			flags = append(flags, f.Tags...)
			flags = append(flags, f.RiskTags...)
		} else if level == 1 && len(f.RiskTags) > 0 {
			flags = append(flags, f.RiskTags...)
		}
		if len(flags) > 0 {
			fmt.Fprintf(&b, "- %s [%s] (%s)\n", f.Path, shortStatus(f.Status), strings.Join(flags, ","))
		} else {
			fmt.Fprintf(&b, "- %s [%s]\n", f.Path, shortStatus(f.Status))
		}
	}

	// Changed seeds.
	if len(idx.Seeds) > 0 {
		b.WriteString("seeds:\n")
		if level < 2 {
			for _, s := range idx.Seeds {
				loc := s.FilePath
				if s.StartLine > 0 {
					loc = fmt.Sprintf("%s:%d-%d", s.FilePath, s.StartLine, s.EndLine)
				}
				if level == 0 && s.Signature != "" {
					fmt.Fprintf(&b, "- %s %s (%s) [%s]\n", loc, s.QualifiedName, truncateInline(s.Signature, 80), strings.Join(s.Tags, ","))
				} else if level == 0 && len(s.Tags) > 0 {
					fmt.Fprintf(&b, "- %s %s [%s]\n", loc, s.QualifiedName, strings.Join(s.Tags, ","))
				} else {
					fmt.Fprintf(&b, "- %s %s\n", loc, s.QualifiedName)
				}
			}
		} else {
			// Group seeds per file on one line.
			byFile := make(map[string][]string)
			for _, s := range idx.Seeds {
				byFile[s.FilePath] = append(byFile[s.FilePath], s.QualifiedName)
			}
			paths := sortedKeys(byFile)
			for _, p := range paths {
				fmt.Fprintf(&b, "- %s: %s\n", p, strings.Join(byFile[p], ", "))
			}
		}
	}

	// Impacted callers with distances.
	if len(idx.Impacted) > 0 {
		b.WriteString("impacted:\n")
		if level < 2 {
			for _, imp := range idx.Impacted {
				if level == 0 && imp.Signature != "" {
					fmt.Fprintf(&b, "- d%d %s:%s (%s)\n", imp.Distance, imp.FilePath, imp.QualifiedName, truncateInline(imp.Signature, 64))
				} else {
					fmt.Fprintf(&b, "- d%d %s:%s\n", imp.Distance, imp.FilePath, imp.QualifiedName)
				}
			}
		} else {
			// Group impacted symbols by distance.
			byDist := make(map[int][]string)
			for _, imp := range idx.Impacted {
				byDist[imp.Distance] = append(byDist[imp.Distance], fmt.Sprintf("%s:%s", imp.FilePath, imp.QualifiedName))
			}
			dists := make([]int, 0, len(byDist))
			for d := range byDist {
				dists = append(dists, d)
			}
			sort.Ints(dists)
			for _, d := range dists {
				fmt.Fprintf(&b, "- d%d: %s\n", d, strings.Join(byDist[d], ", "))
			}
		}
	}

	// Affected tests.
	if len(idx.Tests) > 0 {
		parts := make([]string, 0, len(idx.Tests))
		for _, t := range idx.Tests {
			parts = append(parts, fmt.Sprintf("%s(d%d)", t.Path, t.Distance))
		}
		fmt.Fprintf(&b, "tests: %s\n", strings.Join(parts, ", "))
	}

	// Unattributed markers (always preserved).
	if len(idx.Unattributed) > 0 {
		b.WriteString("unattributed:\n")
		for _, u := range idx.Unattributed {
			if u.NearestSymbol != "" && level == 0 {
				fmt.Fprintf(&b, "- %s (%s; near %s)\n", u.Path, u.Reason, u.NearestSymbol)
			} else {
				fmt.Fprintf(&b, "- %s (%s)\n", u.Path, u.Reason)
			}
		}
	}

	return b.String()
}

func lookupSymbolMeta(meta map[string]SymbolMetadata, filePath, qualifiedName string) SymbolMetadata {
	if len(meta) == 0 {
		return SymbolMetadata{}
	}
	if m, ok := meta[filePath+":"+qualifiedName]; ok {
		return m
	}
	if m, ok := meta[qualifiedName]; ok {
		return m
	}
	return SymbolMetadata{}
}

func classifyTags(filePath, symbol, signature string, boundaries, riskTags []string) []string {
	var tags []string
	lowerPath := strings.ToLower(filePath)
	lowerSym := strings.ToLower(symbol + " " + signature)

	if verify.IsSensitivePRPath(filePath) {
		tags = append(tags, TagSensitive, TagSecurityBoundary, TagConfig)
	}
	if isTestPath(lowerPath) || strings.HasPrefix(strings.ToLower(symbol), "test") {
		tags = append(tags, TagTest)
	}
	if matchesAny(lowerPath, "auth", "acl", "rbac", "token", "jwt", "session", "oauth", "crypto", "secret", "policy", "security", "perm", "sign", "verify", "middleware", "login") ||
		matchesAny(lowerSym, "auth", "token", "secret", "password", "crypt", "sign", "verify", "perm", "policy", "sanitize", "escape", "exec", "eval", "jwt", "csrf", "xss") {
		tags = append(tags, TagSecurityBoundary)
	}
	if matchesAny(lowerPath, "api", "handler", "http", "rpc", "serve", "route", "sql", "db", "query", "store", "repo", "client", "net", "grpc", "webhook", "migration") ||
		matchesAny(lowerSym, "query", "sql", "exec", "http", "request", "response", "handler", "serve", "parse", "decode", "unmarshal", "read", "write", "fetch", "dial") {
		tags = append(tags, TagIOBoundary, TagSecurityBoundary)
	}
	if matchesAny(lowerPath, "state", "store", "db", "ledger", "cache", "engine", "service", "core", "worker", "queue", "scheduler", "budget", "migration", "model") ||
		matchesAny(lowerSym, "update", "mutate", "set", "delete", "insert", "apply", "commit", "transition", "settle", "reconcile", "compute", "calc", "process", "validate") {
		tags = append(tags, TagStateMutation)
	}
	if matchesAny(lowerPath, "lock", "mutex", "pool", "async", "worker", "queue", "concurrent", "sync", "stream") ||
		matchesAny(lowerSym, "lock", "mutex", "atomic", "chan", "go", "sync", "pool", "lease", "race", "wait") {
		tags = append(tags, TagConcurrency, TagStateMutation)
	}
	if matchesAny(lowerPath, ".yml", ".yaml", ".toml", ".json", "config", "dockerfile", "makefile", ".github/") {
		tags = append(tags, TagConfig)
	}
	if matchesAny(lowerPath, "ui/", "frontend/", "components/", ".tsx", ".jsx", ".svelte", ".css", ".html") {
		tags = append(tags, TagUI)
	}
	for _, bnd := range boundaries {
		lb := strings.ToLower(strings.TrimSpace(bnd))
		if lb != "" {
			tags = append(tags, lb)
		}
	}
	for _, rt := range riskTags {
		lrt := strings.ToLower(strings.TrimSpace(rt))
		if lrt == "" {
			continue
		}
		tags = append(tags, lrt)
		if matchesAny(lrt, "secret", "security", "inject", "auth", "hijack") {
			tags = append(tags, TagSecurityBoundary)
		}
		if matchesAny(lrt, "stub", "assert", "race", "panic", "error") {
			tags = append(tags, TagStateMutation)
		}
	}
	if len(tags) == 0 {
		tags = append(tags, TagStateMutation)
	}
	return dedupeSorted(tags)
}

func isTestPath(lowerPath string) bool {
	return strings.HasSuffix(lowerPath, "_test.go") ||
		strings.Contains(lowerPath, "/test/") ||
		strings.Contains(lowerPath, "/tests/") ||
		strings.Contains(lowerPath, ".test.") ||
		strings.Contains(lowerPath, ".spec.")
}

func matchesAny(s string, needles ...string) bool {
	for _, n := range needles {
		if strings.Contains(s, n) {
			return true
		}
	}
	return false
}

func shortSHA(sha string) string {
	if len(sha) > 8 {
		return sha[:8]
	}
	return sha
}

func shortStatus(status string) string {
	switch strings.ToLower(status) {
	case "modified":
		return "M"
	case "added":
		return "A"
	case "deleted":
		return "D"
	case "renamed":
		return "R"
	default:
		if status == "" {
			return "M"
		}
		return status
	}
}

func truncateInline(s string, maxChars int) string {
	s = strings.Join(strings.Fields(s), " ")
	if len(s) <= maxChars {
		return s
	}
	return s[:maxChars-3] + "..."
}

func truncateToTokens(s string, maxTokens int) string {
	if maxTokens <= 0 {
		return ""
	}
	if EstimateTokens(s) <= maxTokens {
		return s
	}
	maxBytes := maxTokens * 4
	if maxBytes > len(s) {
		maxBytes = len(s)
	}
	if maxBytes <= 24 {
		return s[:maxBytes]
	}
	cut := s[:maxBytes-24]
	if nl := strings.LastIndexByte(cut, '\n'); nl > maxBytes/2 {
		cut = cut[:nl]
	}
	return cut + "\n... (budget capped)\n"
}

func dedupeSorted(in []string) []string {
	if len(in) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(in))
	out := make([]string, 0, len(in))
	for _, s := range in {
		s = strings.TrimSpace(s)
		if s == "" {
			continue
		}
		if _, dup := seen[s]; !dup {
			seen[s] = struct{}{}
			out = append(out, s)
		}
	}
	sort.Strings(out)
	return out
}

func appendUniqueSorted(base []string, extra ...string) []string {
	return dedupeSorted(append(append([]string(nil), base...), extra...))
}

func sortedKeys[V any](m map[string]V) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}
