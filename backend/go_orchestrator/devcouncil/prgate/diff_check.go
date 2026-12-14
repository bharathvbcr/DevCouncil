package prgate

import (
	"fmt"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

// Diff-check error and degraded codes (fixed privacy-safe vocabulary).
const (
	DiffCheckErrUnavailable  = "diff_check_unavailable"
	DiffCheckErrHeadMismatch = "diff_check_head_mismatch"
	DiffCheckErrInvalidPath  = "diff_check_invalid_path"

	DiffCheckDegFileTooLarge        = "diff_check_file_too_large"
	DiffCheckDegParseFailed         = "diff_check_parse_failed"
	DiffCheckDegFileNotIndexed      = "diff_check_file_not_indexed"
	DiffCheckDegUnreadableSource    = "diff_check_unreadable_source"
	DiffCheckDegRouteScanIncomplete = "diff_check_route_scan_incomplete"
	DiffCheckDegCancelled           = "diff_check_cancelled"
	DiffCheckDegIncomplete          = "diff_check_incomplete"
)

// FixedDiffCheckDegradedMessage returns the fixed, privacy-safe description for
// a DevMap diff-check degraded code.
func FixedDiffCheckDegradedMessage(code string) string {
	switch code {
	case "file_too_large", DiffCheckDegFileTooLarge:
		return "Changed source file exceeded DevMap size limit; breaking-change analysis is incomplete."
	case "parse_failed", DiffCheckDegParseFailed:
		return "Changed source file failed to parse cleanly; breaking-change analysis is incomplete."
	case "file_not_indexed", DiffCheckDegFileNotIndexed:
		return "Changed source file is missing from the DevMap index; breaking-change analysis is incomplete."
	case "unreadable_source", DiffCheckDegUnreadableSource:
		return "Changed source file could not be read for breaking-change analysis."
	case "route_scan_incomplete", "route_graph_unavailable", DiffCheckDegRouteScanIncomplete:
		return "API route shape scan did not complete; route contract analysis is incomplete."
	case "cancelled", DiffCheckDegCancelled:
		return "DevMap breaking-change check was cancelled before completion."
	default:
		return "DevMap breaking-change check degraded and could not run completely."
	}
}

func mapDiffCheckDegradedCode(raw string) string {
	switch raw {
	case "file_too_large":
		return DiffCheckDegFileTooLarge
	case "parse_failed":
		return DiffCheckDegParseFailed
	case "file_not_indexed":
		return DiffCheckDegFileNotIndexed
	case "unreadable_source":
		return DiffCheckDegUnreadableSource
	case "route_scan_incomplete", "route_graph_unavailable":
		return DiffCheckDegRouteScanIncomplete
	case "cancelled":
		return DiffCheckDegCancelled
	default:
		return DiffCheckDegIncomplete
	}
}

// QualifyDiffCheck validates a DevMap diff-check result against headSHA and
// translates breaking changes and degraded diagnostics into privacy-safe
// prgate items.
func QualifyDiffCheck(dc *devmap.DiffCheck, dcErr error, headSHA, mode string) (DiffCheckQualification, []FindingItem, []DegradedItem) {
	q, findings, _, degraded := qualifyDiffCheck(dc, dcErr, headSHA, mode)
	return q, findings, degraded
}

// qualifyDiffCheck is QualifyDiffCheck that also returns, parallel to the
// findings, the identity of the break each finding reports, so Evaluate can
// match a preview or shape-check copy of the same break to it.
func qualifyDiffCheck(dc *devmap.DiffCheck, dcErr error, headSHA, mode string) (DiffCheckQualification, []FindingItem, []diffCheckBreak, []DegradedItem) {
	q := DiffCheckQualification{}
	if dcErr != nil || dc == nil {
		q.Error = true
		q.ErrorCode = DiffCheckErrUnavailable
		return q, nil, nil, []DegradedItem{{
			Code:    DiffCheckErrUnavailable,
			Message: "DevMap breaking-change check could not run.",
		}}
	}

	q.HeadSHA = dc.HeadSHA
	if dc.HeadSHA == "" || !gitrev.IsSHA40(headSHA) || dc.HeadSHA != headSHA {
		q.Error = true
		q.ErrorCode = DiffCheckErrHeadMismatch
		return q, nil, nil, []DegradedItem{{
			Code:    DiffCheckErrHeadMismatch,
			Message: "DevMap breaking-change check head SHA disagrees with PR head SHA.",
		}}
	}

	// Validate every repository path before trusting it.
	for _, f := range dc.Findings {
		if f.Path != "" {
			if err := gitrev.CheckRepoPath(f.Path); err != nil {
				q.Error = true
				q.ErrorCode = DiffCheckErrInvalidPath
				return q, nil, nil, []DegradedItem{{
					Code:    DiffCheckErrInvalidPath,
					Message: "DevMap breaking-change check returned an invalid repository path.",
				}}
			}
		}
	}
	for _, d := range dc.Degraded {
		if d.Path != "" {
			if err := gitrev.CheckRepoPath(d.Path); err != nil {
				q.Error = true
				q.ErrorCode = DiffCheckErrInvalidPath
				return q, nil, nil, []DegradedItem{{
					Code:    DiffCheckErrInvalidPath,
					Message: "DevMap breaking-change check returned an invalid degraded path.",
				}}
			}
		}
	}

	q.Available = true
	q.Complete = dc.Complete && !dc.Cancelled && len(dc.Degraded) == 0
	q.FilesChecked = dc.FilesChecked
	q.FindingsCount = len(dc.Findings)

	blocking := mode == "enforce"
	severity := "medium"
	if blocking {
		severity = "high"
	}

	type identified struct {
		item  FindingItem
		ident diffCheckBreak
	}
	rows := make([]identified, 0, len(dc.Findings))
	for i, f := range dc.Findings {
		gapType := diffCheckGapType(f.Kind)
		line := 0
		if f.Line != nil && *f.Line > 0 {
			line = *f.Line
		}
		rows = append(rows, identified{
			item: FindingItem{
				ID:         fmt.Sprintf("devmap-diff-check-%03d", i+1),
				GapType:    gapType,
				Severity:   severity,
				Blocking:   blocking,
				HardSafety: false,
				Path:       redactSecretPath(f.Path),
				Line:       line,
				Message:    FixedGapMessage(gapType),
			},
			ident: diffCheckBreakOf(f),
		})
	}
	sort.Slice(rows, func(i, j int) bool {
		a, b := rows[i].item, rows[j].item
		if a.Path != b.Path {
			return a.Path < b.Path
		}
		if a.Line != b.Line {
			return a.Line < b.Line
		}
		return a.GapType < b.GapType
	})
	findings := make([]FindingItem, len(rows))
	idents := make([]diffCheckBreak, len(rows))
	for i, r := range rows {
		findings[i] = r.item
		idents[i] = r.ident
	}

	degraded := make([]DegradedItem, 0, len(dc.Degraded))
	for _, d := range dc.Degraded {
		code := mapDiffCheckDegradedCode(d.Code)
		degraded = append(degraded, DegradedItem{
			Code:    code,
			Path:    redactSecretPath(d.Path),
			Message: FixedDiffCheckDegradedMessage(d.Code),
		})
	}
	if !dc.Complete && len(degraded) == 0 {
		degraded = append(degraded, DegradedItem{
			Code:    DiffCheckDegIncomplete,
			Message: FixedDiffCheckDegradedMessage(DiffCheckDegIncomplete),
		})
	}

	return q, findings, idents, sortDegradedItems(degraded)
}

// diffCheckGapType maps a DevMap diff-check finding kind onto the fixed gap
// vocabulary; an unknown kind is treated as a signature change.
func diffCheckGapType(kind string) string {
	switch kind {
	case "breaking_symbol_removed", "breaking_signature_changed", "api_shape_mismatch":
		return kind
	default:
		return "breaking_signature_changed"
	}
}

// breakingSymbolKey is the identity of a symbol-level break shared by the
// range diff-check and the per-file preview producers: the same gap type, the
// same changed file and the same qualified symbol name. Both producers derive
// these from the same DevMap preview delta, so equal keys describe one break.
//
// The key is not unique per symbol: overloads (C++, Java, TypeScript overload
// signatures) can share one qualified name in one file. The diff-check reports
// at most one finding per qualified name (it attaches the name's callers to the
// first symbol carrying it), while the preview reports every symbol row. The
// match is therefore one-for-one (reportedBreaks.takeSymbol), so a second
// overload's break is still reported. The path is the unredacted repository
// path on both sides; redaction applies only to the displayed path, so two
// secret-spelled files never share a key.
func breakingSymbolKey(gapType, path, qualifiedName string) string {
	return gapType + "\x00" + path + "\x00" + qualifiedName
}

// diffCheckBreak is the identity of the break one diff-check finding
// reports, as far as the finding carries it. A symbol break is identified by
// breakingSymbolKey; an API shape break by its verb and route path plus the
// file the finding names. Neither field set means the finding carries no
// usable identity and is never matched.
type diffCheckBreak struct {
	symbolKey string

	// isRoute marks an api_shape_mismatch finding with a route path. The
	// diff-check does not carry the DevMap route id ("file::VERB path"): its
	// path is a changed file among the route's handler and consumer files,
	// which is the route's declaring file in the usual case but is not
	// guaranteed to be.
	isRoute   bool
	routeFile string
	routeVerb string
	routePath string
}

func diffCheckBreakOf(f devmap.DiffCheckFinding) diffCheckBreak {
	switch f.Kind {
	case "breaking_symbol_removed", "breaking_signature_changed":
		if f.Path == "" || f.QualifiedName == "" {
			return diffCheckBreak{}
		}
		return diffCheckBreak{symbolKey: breakingSymbolKey(f.Kind, f.Path, f.QualifiedName)}
	case "api_shape_mismatch":
		if f.Route == "" {
			return diffCheckBreak{}
		}
		return diffCheckBreak{isRoute: true, routeFile: f.Path, routeVerb: normalizeRouteVerb(f.Verb), routePath: f.Route}
	default:
		// An unknown kind is reported as a signature change, but it is not
		// known to be the same break as a preview signature change, so it is
		// never matched against one.
		return diffCheckBreak{}
	}
}

// normalizeRouteVerb spells a verb the way both producers compare it: DevMap
// writes a missing verb as "ANY".
func normalizeRouteVerb(verb string) string {
	verb = strings.ToUpper(strings.TrimSpace(verb))
	if verb == "" {
		return "ANY"
	}
	return verb
}

// shapeRowKey is the key shape-check rows are de-duplicated by: the DevMap
// route id, which names the declaring file when a route node declared it.
func shapeRowKey(c devmap.ShapeCheckItem) string {
	if c.RouteID != "" {
		return c.RouteID
	}
	return c.Verb + " " + c.Route
}

// shapeRowFile recovers the declaring file from a route id of the form
// "file::VERB path"; it is empty for an edge-only id ("VERB path").
func shapeRowFile(c devmap.ShapeCheckItem) string {
	suffix := "::" + c.Verb + " " + c.Route
	if c.Route == "" || !strings.HasSuffix(c.RouteID, suffix) {
		return ""
	}
	return strings.TrimSuffix(c.RouteID, suffix)
}

func shapeRowIsMismatch(c devmap.ShapeCheckItem) bool {
	return c.Mismatch || len(c.MissingInHandler) > 0
}

// reportedBreaks holds the breaks a qualified diff-check reported, each with
// the index of its finding in the report. Each diff-check finding absorbs at
// most one copy of its break from the preview or shape-check producer, so a
// break reported N times by one producer and M times by the other is reported
// max(N, M) times, never fewer than either producer alone would give.
type reportedBreaks struct {
	symbols map[string][]int
	routes  []routeBreak
}

type routeBreak struct {
	index int
	ident diffCheckBreak
}

func (b *reportedBreaks) add(index int, ident diffCheckBreak) {
	switch {
	case ident.symbolKey != "":
		if b.symbols == nil {
			b.symbols = make(map[string][]int)
		}
		b.symbols[ident.symbolKey] = append(b.symbols[ident.symbolKey], index)
	case ident.isRoute:
		b.routes = append(b.routes, routeBreak{index: index, ident: ident})
	}
}

// takeSymbol consumes one unmatched diff-check finding with the given symbol
// key and returns its index.
func (b *reportedBreaks) takeSymbol(key string) (int, bool) {
	idx := b.symbols[key]
	if len(idx) == 0 {
		return 0, false
	}
	b.symbols[key] = idx[1:]
	return idx[0], true
}

// matchRoutes pairs the diff-check route breaks with shape-check mismatch
// rows and returns row key -> diff-check finding index. rows is every distinct
// shape-check row, mismatched or not. A diff-check break matches a row when
//   - the row is a mismatch whose route id names the finding's file, verb and
//     path; or
//   - exactly one shape-check row has the finding's verb and path, and it is
//     a mismatch.
//
// When several routes share the verb and path (two files each serving
// GET /users) and the file does not single one out, the finding is not
// matched: both breaks are reported rather than one dropped on a guess.
func (b *reportedBreaks) matchRoutes(rows []devmap.ShapeCheckItem) map[string]int {
	matched := make(map[string]int)
	if len(b.routes) == 0 {
		return matched
	}
	byVerbPath := make(map[string][]devmap.ShapeCheckItem)
	for _, c := range rows {
		if c.Route == "" {
			continue
		}
		vp := normalizeRouteVerb(c.Verb) + " " + c.Route
		byVerbPath[vp] = append(byVerbPath[vp], c)
	}
	for _, r := range b.routes {
		cands := byVerbPath[r.ident.routeVerb+" "+r.ident.routePath]
		var hit *devmap.ShapeCheckItem
		if r.ident.routeFile != "" {
			for i := range cands {
				if shapeRowIsMismatch(cands[i]) && shapeRowFile(cands[i]) == r.ident.routeFile {
					if _, taken := matched[shapeRowKey(cands[i])]; !taken {
						hit = &cands[i]
						break
					}
				}
			}
		}
		if hit == nil && len(cands) == 1 && shapeRowIsMismatch(cands[0]) {
			if _, taken := matched[shapeRowKey(cands[0])]; !taken {
				hit = &cands[0]
			}
		}
		if hit != nil {
			matched[shapeRowKey(*hit)] = r.index
		}
	}
	return matched
}

// severityRank orders the severities a finding can carry.
func severityRank(severity string) int {
	switch severity {
	case "critical":
		return 4
	case "high":
		return 3
	case "medium":
		return 2
	case "low":
		return 1
	default:
		return 0
	}
}

// strengthenFinding folds a second producer's copy of the same break into the
// kept finding: the kept finding carries the higher severity and is blocking
// when either copy is. It reports whether the finding became blocking.
func strengthenFinding(item *FindingItem, severity string, blocking bool) bool {
	if severityRank(severity) > severityRank(item.Severity) {
		item.Severity = severity
	}
	if blocking && !item.Blocking {
		item.Blocking = true
		return true
	}
	return false
}
