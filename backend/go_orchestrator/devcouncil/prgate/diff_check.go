package prgate

import (
	"fmt"
	"sort"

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
	q := DiffCheckQualification{}
	if dcErr != nil || dc == nil {
		q.Error = true
		q.ErrorCode = DiffCheckErrUnavailable
		return q, nil, []DegradedItem{{
			Code:    DiffCheckErrUnavailable,
			Message: "DevMap breaking-change check could not run.",
		}}
	}

	q.HeadSHA = dc.HeadSHA
	if dc.HeadSHA == "" || !gitrev.IsSHA40(headSHA) || dc.HeadSHA != headSHA {
		q.Error = true
		q.ErrorCode = DiffCheckErrHeadMismatch
		return q, nil, []DegradedItem{{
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
				return q, nil, []DegradedItem{{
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
				return q, nil, []DegradedItem{{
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

	findings := make([]FindingItem, 0, len(dc.Findings))
	for i, f := range dc.Findings {
		gapType := diffCheckGapType(f.Kind)
		line := 0
		if f.Line != nil && *f.Line > 0 {
			line = *f.Line
		}
		findings = append(findings, FindingItem{
			ID:         fmt.Sprintf("devmap-diff-check-%03d", i+1),
			GapType:    gapType,
			Severity:   severity,
			Blocking:   blocking,
			HardSafety: false,
			Path:       redactSecretPath(f.Path),
			Line:       line,
			Message:    FixedGapMessage(gapType),
		})
	}
	sort.Slice(findings, func(i, j int) bool {
		if findings[i].Path != findings[j].Path {
			return findings[i].Path < findings[j].Path
		}
		if findings[i].Line != findings[j].Line {
			return findings[i].Line < findings[j].Line
		}
		return findings[i].GapType < findings[j].GapType
	})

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

	return q, findings, sortDegradedItems(degraded)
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
func breakingSymbolKey(gapType, path, qualifiedName string) string {
	return gapType + "\x00" + path + "\x00" + qualifiedName
}

// apiShapeRouteKey is the identity of an API shape mismatch shared by the
// range diff-check and the shape-check producers: the route's verb and path.
// DevMap diff-check reports a missing verb as "ANY"; a shape-check row with no
// route path falls back to its route id, which has the same "VERB path" form.
func apiShapeRouteKey(verb, route, routeID string) string {
	if route == "" {
		return "api_shape_mismatch\x00" + routeID
	}
	if verb == "" {
		verb = "ANY"
	}
	return "api_shape_mismatch\x00" + verb + " " + route
}

// diffCheckBreakKeys returns the identities of the breaks a qualified DevMap
// diff-check already reported, so the preview and shape-check producers can
// skip the same break instead of reporting it twice. A finding without a
// usable identity (no qualified name, or no route) yields no key, so a
// preview or shape-check finding is never dropped on a guess.
func diffCheckBreakKeys(dc *devmap.DiffCheck) map[string]struct{} {
	keys := make(map[string]struct{})
	if dc == nil {
		return keys
	}
	for _, f := range dc.Findings {
		gapType := diffCheckGapType(f.Kind)
		switch gapType {
		case "api_shape_mismatch":
			if f.Route == "" {
				continue
			}
			keys[apiShapeRouteKey(f.Verb, f.Route, "")] = struct{}{}
		default:
			if f.Path == "" || f.QualifiedName == "" {
				continue
			}
			keys[breakingSymbolKey(gapType, f.Path, f.QualifiedName)] = struct{}{}
		}
	}
	return keys
}
