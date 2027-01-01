package verify

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

const (
	devMapBinaryEnvPrimary   = "MANVI_MAP_BINARY"
	devMapBinaryEnvSecondary = "DEVMAP_BIN"
	devMapConeDepth          = 2
	devMapMaxAffectedTargets = 128
	devMapMaxNeighborBatch   = 16
)

// DevMapClient resolves the devmap binary for a repository and returns a warm
// stdio client (keeping CGO_ENABLED=0), or nil when no binary is installed and
// no explicit override was set.
func DevMapClient(root string) *devmap.Client {
	override := devMapEnvOverride()
	binary, err := proc.ResolveComponent("devmap", root, override)
	if err != nil {
		if override.Path != "" {
			if abs, absErr := filepath.Abs(override.Path); absErr == nil {
				return devmap.NewWarm(abs, root)
			}
			return devmap.NewWarm(override.Path, root)
		}
		return nil
	}
	return devmap.NewWarm(binary, root)
}

func devMapEnvOverride() proc.Override {
	if ov := proc.EnvOverride(devMapBinaryEnvPrimary); ov.Path != "" {
		return ov
	}
	return proc.EnvOverride(devMapBinaryEnvSecondary)
}

// HasDevMapIndex reports whether root already has a DevMap store or legacy
// state artifact on disk (`<stateDir>/codeintel/devmap.sqlite`, stacked
// worktree `delta.sqlite` / `stack_lease.json`, `code_graph.json`,
// `repo_map.json`, or legacy `codeintel.db`).
func HasDevMapIndex(root string) bool {
	if root == "" {
		return false
	}
	if devmap.HasStore(root) {
		return true
	}
	candidates := []string{
		repomap.StorePath(root),
		repomap.CodeGraphPath(root),
		repomap.RepoMapPath(root),
		filepath.Join(repomap.StateDir(root), "codeintel.db"),
	}
	for _, p := range candidates {
		if info, err := os.Stat(p); err == nil && !info.IsDir() {
			return true
		}
	}
	return false
}

// CollectDevMapCone queries devmap.Client for symbol impact cones against the
// task's planned files and maps DevMap completeness signals (walk_incomplete,
// truncated, partial_parse, blast completeness) directly into
// DevMapConeEvidence and its embedded DevMapCompletenessEnvelope.
//
// Missing or stale DevMap indexes fail closed by setting WalkIncomplete=true so
// VerifyDevMapCone records explicit DegradedReasons at StrengthDerived instead
// of reporting a clean architectural pass.
func CollectDevMapCone(
	ctx context.Context,
	dm *devmap.Client,
	root string,
	changedFiles []string,
	plannedFiles []dc.PlannedFile,
	baseSHA string,
) *DevMapConeEvidence {
	return CollectDevMapConeWithGrep(
		ctx,
		dm,
		devmap.ResolveLexicalFallbackClient(root),
		root,
		changedFiles,
		plannedFiles,
		baseSHA,
		devmap.LexicalFallbackOptions{},
	)
}

// CollectDevMapConeWithGrep behaves like CollectDevMapCone and accepts an
// explicit optional LexicalSearcher (such as `*dcgrep.Client`) and bounds for
// derived lexical fallback annotations when CompletenessEnvelope.WalkIncomplete
// is true.
func CollectDevMapConeWithGrep(
	ctx context.Context,
	dm *devmap.Client,
	grepSearcher devmap.LexicalSearcher,
	root string,
	changedFiles []string,
	plannedFiles []dc.PlannedFile,
	baseSHA string,
	fallbackOpts devmap.LexicalFallbackOptions,
) *DevMapConeEvidence {
	if len(changedFiles) == 0 {
		return nil
	}
	if dm == nil {
		if HasDevMapIndex(root) {
			env := devmap.DevMapCompletenessEnvelope{
				SchemaVersion:   devmap.CompletenessEnvelopeSchemaVersion,
				Complete:        false,
				WalkIncomplete:  devmap.WalkIncompleteReason("devmap_binary_unavailable"),
				DegradedReasons: []string{"devmap_binary_unavailable"},
			}
			env.Normalize()
			return &DevMapConeEvidence{
				WalkIncomplete:       true,
				CompletenessEnvelope: env,
			}
		}
		return nil
	}

	ev := &DevMapConeEvidence{}
	partialSet := map[string]struct{}{}
	var envelopes []devmap.DevMapCompletenessEnvelope

	status, statusErr := dm.Status(ctx)
	if statusErr != nil {
		envelopes = append(envelopes, devmap.CompletenessEnvelopeFromStatus(nil))
		ev.WalkIncomplete = true
	} else {
		statusEnv := devmap.CompletenessEnvelopeFromStatus(status)
		envelopes = append(envelopes, statusEnv)
		if statusEnv.IsWalkIncomplete() || statusEnv.Stale {
			ev.WalkIncomplete = true
		}
	}
	if status != nil && len(status.CoverageGaps) > 0 {
		for _, p := range extractPartialParseFiles(status.CoverageGaps) {
			partialSet[p] = struct{}{}
		}
	}

	plannedSet := make(map[string]bool, len(plannedFiles))
	plannedPaths := make([]string, 0, len(plannedFiles))
	for _, pf := range plannedFiles {
		if pf.AllowedChange == dc.ChangeReadOnly {
			continue
		}
		norm := normalizeConePath(pf.Path)
		if norm == "" || plannedSet[norm] {
			continue
		}
		plannedSet[norm] = true
		plannedPaths = append(plannedPaths, norm)
	}
	sort.Strings(plannedPaths)

	inConeFiles := make(map[string]bool, len(plannedPaths))
	inConeSymbols := map[string]bool{}
	for _, p := range plannedPaths {
		inConeFiles[p] = true
	}

	// Query the planned dependency cone when planned files exist.
	if len(plannedPaths) > 0 {
		targets := plannedPaths
		if len(targets) > devMapMaxAffectedTargets {
			targets = targets[:devMapMaxAffectedTargets]
			ev.Truncated = true
			envelopes = append(envelopes, devmap.DevMapCompletenessEnvelope{
				SchemaVersion:   devmap.CompletenessEnvelopeSchemaVersion,
				Truncated:       true,
				DegradedReasons: []string{"cone_targets_truncated"},
			})
		}
		envelopes = append(envelopes, queryPlannedCone(ctx, dm, targets, ev, inConeFiles, inConeSymbols, partialSet)...)
	}

	// Collect changed symbols from Blast (when verifying a commit range) or from
	// Neighbors on changed files outside the planned set.
	type changedTouch struct {
		file string
		sym  string
	}
	var touches []changedTouch
	coveredChangedFiles := map[string]bool{}
	var fallbackQueries []string

	if baseSHA != "" {
		blast, bErr := dm.Blast(ctx, baseSHA)
		if bErr != nil || blast == nil {
			envelopes = append(envelopes, devmap.CompletenessEnvelopeFromBlast(nil))
			ev.WalkIncomplete = true
		} else {
			blastEnv := devmap.CompletenessEnvelopeFromBlast(blast)
			envelopes = append(envelopes, blastEnv)
			if blastEnv.IsWalkIncomplete() {
				ev.WalkIncomplete = true
			}
			if blastEnv.Truncated {
				ev.Truncated = true
			}
			for _, seed := range blast.Seeds {
				fp := normalizeConePath(seed.FilePath)
				if fp == "" {
					continue
				}
				coveredChangedFiles[fp] = true
				formatted := formatConeSymbol(fp, seed.QualifiedName)
				fallbackQueries = append(fallbackQueries, seed.QualifiedName)
				touches = append(touches, changedTouch{
					file: fp,
					sym:  formatted,
				})
			}
		}
	}

	// For any changed file outside plannedSet not already attributed by Blast,
	// query Neighbors to resolve symbol names (falling back to the file path).
	var unresolvedOutFiles []string
	for _, raw := range changedFiles {
		fp := normalizeConePath(raw)
		if fp == "" || plannedSet[fp] || coveredChangedFiles[fp] {
			continue
		}
		unresolvedOutFiles = append(unresolvedOutFiles, fp)
	}
	sort.Strings(unresolvedOutFiles)

	if len(plannedPaths) > 0 && len(unresolvedOutFiles) > 0 {
		fileSyms := queryChangedFileSymbols(ctx, dm, unresolvedOutFiles, ev)
		for _, fp := range unresolvedOutFiles {
			syms := fileSyms[fp]
			if len(syms) == 0 {
				touches = append(touches, changedTouch{file: fp, sym: fp})
				continue
			}
			for _, sym := range syms {
				fallbackQueries = append(fallbackQueries, sym)
				touches = append(touches, changedTouch{file: fp, sym: sym})
			}
		}
	}

	// Identify out-of-cone touches when planned scope is defined.
	if len(plannedPaths) > 0 {
		outSet := map[string]struct{}{}
		for _, t := range touches {
			if plannedSet[t.file] || inConeFiles[t.file] || inConeSymbols[t.sym] {
				continue
			}
			outSet[t.sym] = struct{}{}
		}
		for sym := range outSet {
			ev.OutOfConeTouches = append(ev.OutOfConeTouches, sym)
		}
		sort.Strings(ev.OutOfConeTouches)
	}

	for p := range partialSet {
		ev.PartialParseFiles = append(ev.PartialParseFiles, p)
	}
	sort.Strings(ev.PartialParseFiles)

	// Merge any flags observed by neighbors/parseConeEnvelope into the shared envelope.
	if ev.WalkIncomplete || ev.Truncated || len(ev.PartialParseFiles) > 0 {
		localEnv := devmap.DevMapCompletenessEnvelope{
			SchemaVersion: devmap.CompletenessEnvelopeSchemaVersion,
			Truncated:     ev.Truncated,
		}
		if ev.WalkIncomplete {
			localEnv.WalkIncomplete = devmap.WalkIncompleteReason("cone_walk_incomplete")
			localEnv.DegradedReasons = append(localEnv.DegradedReasons, "cone_walk_incomplete")
		}
		if ev.Truncated {
			localEnv.DegradedReasons = append(localEnv.DegradedReasons, "cone_truncated")
		}
		if len(ev.PartialParseFiles) > 0 {
			if !localEnv.IsWalkIncomplete() {
				localEnv.WalkIncomplete = devmap.WalkIncompleteReason("cone_partial_parse")
			}
			localEnv.DegradedReasons = append(localEnv.DegradedReasons, "cone_partial_parse")
		}
		localEnv.Normalize()
		envelopes = append(envelopes, localEnv)
	}

	merged := devmap.MergeCompletenessEnvelopes(envelopes...)
	ev.CompletenessEnvelope = merged
	if merged.IsWalkIncomplete() || merged.Stale {
		ev.WalkIncomplete = true
	}
	if merged.Truncated {
		ev.Truncated = true
	}

	// Optional bounded dcgrep lexical fallback when the static walk is
	// incomplete. Tagged strictly at StrengthDerived and never mutates
	// WalkIncomplete or Complete.
	if ev.CompletenessEnvelope.IsWalkIncomplete() && grepSearcher != nil && len(fallbackQueries) > 0 {
		ev.LexicalFallback = devmap.AnnotateLexicalFallback(
			ctx,
			grepSearcher,
			ev.CompletenessEnvelope,
			fallbackQueries,
			fallbackOpts,
		)
	}

	return ev
}

// queryPlannedCone adds what the planned files reach to the cone and returns
// the completeness of each answer.
//
// The files are asked about in batches, because all targets of one devmap
// query share its token budget. An affected answer names the tests that reach
// its targets, not their callers and callees, so Neighbors is asked as well
// for more files than one batch holds and whenever affected gives no answer.
func queryPlannedCone(
	ctx context.Context,
	dm *devmap.Client,
	targets []string,
	ev *DevMapConeEvidence,
	inConeFiles map[string]bool,
	inConeSymbols map[string]bool,
	partialSet map[string]struct{},
) []devmap.DevMapCompletenessEnvelope {
	var envelopes []devmap.DevMapCompletenessEnvelope
	for batch := range slices.Chunk(targets, devMapMaxNeighborBatch) {
		advRes, advErr := dm.Advanced(ctx, devmap.AdvancedQuery{
			Kind:    devmap.QueryAffected,
			Targets: batch,
			Depth:   devMapConeDepth,
		})
		if advErr == nil {
			advEnv := devmap.CompletenessEnvelopeFromAdvancedResult(advRes)
			envelopes = append(envelopes, advEnv)
			if advEnv.IsWalkIncomplete() || advEnv.Stale {
				ev.WalkIncomplete = true
			}
			if advEnv.Truncated {
				ev.Truncated = true
			}
			parseConeEnvelope(advRes.Data, ev, inConeFiles, inConeSymbols, partialSet)
			if len(targets) <= devMapMaxNeighborBatch {
				continue
			}
		}
		if !queryNeighborsCone(ctx, dm, batch, devMapConeDepth, ev, inConeFiles, inConeSymbols) {
			break
		}
	}
	return envelopes
}

// queryNeighborsCone adds the callers and callees of at most
// devMapMaxNeighborBatch targets to the cone. It reports false, and marks the
// walk incomplete, when Neighbors gives no answer.
func queryNeighborsCone(
	ctx context.Context,
	dm *devmap.Client,
	targets []string,
	depth int,
	ev *DevMapConeEvidence,
	inConeFiles map[string]bool,
	inConeSymbols map[string]bool,
) bool {
	res, err := dm.Neighbors(ctx, depth, targets...)
	if err != nil {
		ev.WalkIncomplete = true
		return false
	}
	// A complete answer has one entry per target. devmap drops entries from an
	// answer over its size limit, and Hidden does not count them.
	if res.Hidden > 0 || len(res.Items) < len(targets) {
		ev.Truncated = true
	}
	if res.Stale || len(res.Degraded) > 0 {
		ev.WalkIncomplete = true
	}
	for _, entry := range res.Items {
		for _, e := range entry.Callers.Items {
			recordConeEdge(e, inConeFiles, inConeSymbols)
		}
		for _, e := range entry.Callees.Items {
			recordConeEdge(e, inConeFiles, inConeSymbols)
		}
		if entry.Callers.WalkIncomplete != "" || entry.Callees.WalkIncomplete != "" {
			ev.WalkIncomplete = true
		}
	}
	return true
}

func recordConeEdge(e devmap.Edge, inConeFiles, inConeSymbols map[string]bool) {
	if sf := normalizeConePath(e.SourceFile); sf != "" {
		inConeFiles[sf] = true
		if e.SourceSymbol != "" {
			inConeSymbols[formatConeSymbol(sf, e.SourceSymbol)] = true
		}
	}
	if tf := normalizeConePath(e.TargetFile); tf != "" {
		inConeFiles[tf] = true
		if e.TargetSymbol != "" {
			inConeSymbols[formatConeSymbol(tf, e.TargetSymbol)] = true
		}
	}
}

func queryChangedFileSymbols(
	ctx context.Context,
	dm *devmap.Client,
	files []string,
	ev *DevMapConeEvidence,
) map[string][]string {
	out := make(map[string][]string, len(files))
	seen := make(map[string]map[string]struct{}, len(files))
	wanted := make(map[string]bool, len(files))
	for _, f := range files {
		wanted[f] = true
	}
	addSym := func(file, sym string) {
		file = normalizeConePath(file)
		if !wanted[file] || strings.TrimSpace(sym) == "" {
			return
		}
		full := formatConeSymbol(file, sym)
		if seen[file] == nil {
			seen[file] = map[string]struct{}{}
		}
		if _, dup := seen[file][full]; !dup {
			seen[file][full] = struct{}{}
			out[file] = append(out[file], full)
		}
	}

	for start := 0; start < len(files); start += devMapMaxNeighborBatch {
		end := start + devMapMaxNeighborBatch
		if end > len(files) {
			end = len(files)
		}
		res, err := dm.Neighbors(ctx, 1, files[start:end]...)
		if err != nil {
			ev.WalkIncomplete = true
			continue
		}
		if res.Hidden > 0 {
			ev.Truncated = true
		}
		if res.Stale || len(res.Degraded) > 0 {
			ev.WalkIncomplete = true
		}
		for _, entry := range res.Items {
			if entry.Callers.WalkIncomplete != "" || entry.Callees.WalkIncomplete != "" {
				ev.WalkIncomplete = true
			}
			for _, e := range entry.Callers.Items {
				addSym(e.SourceFile, e.SourceSymbol)
				addSym(e.TargetFile, e.TargetSymbol)
			}
			for _, e := range entry.Callees.Items {
				addSym(e.SourceFile, e.SourceSymbol)
				addSym(e.TargetFile, e.TargetSymbol)
			}
		}
	}
	for f := range out {
		sort.Strings(out[f])
	}
	return out
}

func parseConeEnvelope(
	raw json.RawMessage,
	ev *DevMapConeEvidence,
	inConeFiles map[string]bool,
	inConeSymbols map[string]bool,
	partialSet map[string]struct{},
) {
	if len(raw) == 0 {
		return
	}
	var doc map[string]any
	if err := json.Unmarshal(raw, &doc); err != nil {
		ev.WalkIncomplete = true
		return
	}
	inspectConeMap(doc, ev, inConeFiles, inConeSymbols, partialSet)
}

func inspectConeMap(
	m map[string]any,
	ev *DevMapConeEvidence,
	inConeFiles map[string]bool,
	inConeSymbols map[string]bool,
	partialSet map[string]struct{},
) {
	if m == nil {
		return
	}
	switch v := m["walk_incomplete"].(type) {
	case bool:
		if v {
			ev.WalkIncomplete = true
		}
	case string:
		if strings.TrimSpace(v) != "" {
			ev.WalkIncomplete = true
		}
	}
	if trunc, ok := m["truncated"].(bool); ok && trunc {
		ev.Truncated = true
	}
	if hidden, ok := m["hidden"].(float64); ok && hidden > 0 {
		ev.Truncated = true
	}
	for _, p := range extractPartialParseFiles(m) {
		partialSet[p] = struct{}{}
	}

	if fp := firstString(m, "file_path", "path"); fp != "" {
		norm := normalizeConePath(fp)
		if norm != "" {
			inConeFiles[norm] = true
			if sym := firstString(m, "qualified_name", "symbol_name", "symbol"); sym != "" {
				inConeSymbols[formatConeSymbol(norm, sym)] = true
			}
		}
	}

	for _, key := range []string{"tests", "blast_radius", "layers", "items", "symbols", "nodes"} {
		child, ok := m[key]
		if !ok {
			continue
		}
		switch typed := child.(type) {
		case map[string]any:
			inspectConeMap(typed, ev, inConeFiles, inConeSymbols, partialSet)
		case []any:
			for _, elem := range typed {
				if sub, ok := elem.(map[string]any); ok {
					inspectConeMap(sub, ev, inConeFiles, inConeSymbols, partialSet)
				}
			}
		}
	}
}

func extractPartialParseFiles(m map[string]any) []string {
	if m == nil {
		return nil
	}
	var out []string
	for _, key := range []string{"partial_parse", "partial_parse_files"} {
		raw, ok := m[key]
		if !ok || raw == nil {
			continue
		}
		collectPathStrings(raw, &out)
	}
	return out
}

func collectPathStrings(v any, out *[]string) {
	switch typed := v.(type) {
	case string:
		if norm := normalizeConePath(typed); norm != "" {
			*out = append(*out, norm)
		}
	case []any:
		for _, elem := range typed {
			collectPathStrings(elem, out)
		}
	case map[string]any:
		if p := firstString(typed, "file_path", "path"); p != "" {
			if norm := normalizeConePath(p); norm != "" {
				*out = append(*out, norm)
			}
			return
		}
		if items, ok := typed["items"]; ok {
			collectPathStrings(items, out)
		}
		if files, ok := typed["files"]; ok {
			collectPathStrings(files, out)
		}
	}
}

func firstString(m map[string]any, keys ...string) string {
	for _, k := range keys {
		if s, ok := m[k].(string); ok && strings.TrimSpace(s) != "" {
			return strings.TrimSpace(s)
		}
	}
	return ""
}

func normalizeConePath(p string) string {
	p = strings.ReplaceAll(strings.TrimSpace(p), `\`, "/")
	p = strings.TrimPrefix(p, "./")
	return strings.TrimSuffix(p, "/")
}

func formatConeSymbol(filePath, sym string) string {
	sym = strings.TrimSpace(sym)
	if sym == "" {
		return filePath
	}
	if strings.Contains(sym, "::") || filePath == "" {
		return sym
	}
	return filePath + "::" + sym
}

// ObservationFacts serializes the verification run's DevMapCompletenessEnvelope
// (when present) into canonical Observation.facts entries compatible with
// rust/dc-evidence deterministic replay.
func ObservationFacts(meta runMeta) map[string]any {
	if meta.CompletenessEnvelope == nil {
		return nil
	}
	return meta.CompletenessEnvelope.ObservationFacts()
}
