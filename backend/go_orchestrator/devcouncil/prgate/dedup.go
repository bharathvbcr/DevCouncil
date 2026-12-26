package prgate

import "strings"

// One broken symbol is reported by up to four engines: breaking-check,
// diff-check, the per-file previews and shape-check. deduplicateBreaking counts
// it once. The identity it compares is held in unexported fields, so no symbol
// name reaches a rendered report.

// identify records what a breaking-change finding is about. path is the
// unredacted one, so two withheld files do not read as the same file.
func (f *FindingItem) identify(path, symbol string) {
	symbol = strings.TrimSpace(symbol)
	if path != "" {
		if after, ok := strings.CutPrefix(symbol, path+"::"); ok {
			symbol = after
		}
	}
	f.dedupPath, f.dedupSymbol = path, symbol
}

// breakingFamily maps the engines' spellings of one gap onto one name, and
// answers "" for a finding that is never merged.
func breakingFamily(gapType string) string {
	switch gapType {
	case "breaking_symbol_removed", "breaking_transitive_caller":
		return gapType
	case "breaking_signature_change", "breaking_signature_changed":
		return "breaking_signature_change"
	case "breaking_route_mismatch", "api_shape_mismatch":
		return "breaking_route_mismatch"
	}
	return ""
}

// symbolLeaf is the last segment of a qualified symbol name. A route ("GET
// /a.json") is its own leaf.
func symbolLeaf(symbol string) string {
	if strings.ContainsRune(symbol, ' ') {
		return symbol
	}
	if i := strings.LastIndexAny(symbol, ".:#"); i >= 0 {
		return symbol[i+1:]
	}
	return symbol
}

type breakingKey struct{ family, path, leaf string }

// deduplicateBreaking merges findings of one family about one symbol of one
// file, keeping the first and the strictest of their severity and blocking.
//
// Two findings stay apart when both carry a line and the lines differ, or when
// both qualify the name and the names differ. breaking-check names a symbol
// without its owner while the others qualify it, so a bare name matches a
// qualified one, but only while one qualified name in the file has that leaf. A
// shape-check finding has no path, so it joins the first finding about its route
// that no other shape-check finding joined: two files may each declare the same
// verb and path, and shape-check reports each route once.
func deduplicateBreaking(in []FindingItem) []FindingItem {
	keyOf := func(f FindingItem) (breakingKey, bool) {
		family := breakingFamily(f.GapType)
		if family == "" || f.dedupSymbol == "" {
			return breakingKey{}, false
		}
		return breakingKey{family, f.dedupPath, symbolLeaf(f.dedupSymbol)}, true
	}
	qualified := map[breakingKey]map[string]bool{}
	for _, f := range in {
		if key, ok := keyOf(f); ok && f.dedupSymbol != key.leaf {
			if qualified[key] == nil {
				qualified[key] = map[string]bool{}
			}
			qualified[key][f.dedupSymbol] = true
		}
	}
	sameName := func(key breakingKey, a, b string) bool {
		return a == b || (a == key.leaf || b == key.leaf) && len(qualified[key]) == 1
	}

	out := make([]FindingItem, 0, len(in))
	seen := map[breakingKey][]int{}
	routes := map[string][]int{}
	joined := map[int]bool{}
next:
	for _, f := range in {
		key, ok := keyOf(f)
		if !ok {
			out = append(out, f)
			continue
		}
		if f.GapType == "api_shape_mismatch" && f.dedupPath == "" {
			for _, i := range routes[f.dedupSymbol] {
				if !joined[i] {
					joined[i] = true
					mergeFinding(&out[i], f)
					continue next
				}
			}
			joined[len(out)] = true
			out = append(out, f)
			continue
		}
		for _, i := range seen[key] {
			have := out[i]
			if (have.Line == 0 || f.Line == 0 || have.Line == f.Line) && sameName(key, have.dedupSymbol, f.dedupSymbol) {
				mergeFinding(&out[i], f)
				continue next
			}
		}
		if key.family == "breaking_route_mismatch" {
			routes[f.dedupSymbol] = append(routes[f.dedupSymbol], len(out))
		}
		seen[key] = append(seen[key], len(out))
		out = append(out, f)
	}
	return out
}

// mergeSeverity orders severities for mergeFinding, worst highest; an unknown word
// is lowest, so it never replaces a known one.
var mergeSeverity = map[string]int{"low": 1, "medium": 2, "high": 3, "error": 3, "blocking": 4, "critical": 4}

func mergeFinding(dst *FindingItem, src FindingItem) {
	if dst.Line == 0 {
		dst.Line = src.Line
	}
	// The more qualified name is the more exact identity.
	if len(src.dedupSymbol) > len(dst.dedupSymbol) {
		dst.dedupSymbol = src.dedupSymbol
	}
	dst.Blocking = dst.Blocking || src.Blocking
	dst.HardSafety = dst.HardSafety || src.HardSafety
	if mergeSeverity[strings.ToLower(src.Severity)] > mergeSeverity[strings.ToLower(dst.Severity)] {
		dst.Severity = src.Severity
	}
}
