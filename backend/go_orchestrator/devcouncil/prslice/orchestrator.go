package prslice

import (
	"context"
	"encoding/json"
	"fmt"
	"path/filepath"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// DevMapClient is the minimal interface required by the PR slice orchestrator.
// `*devmap.Client` (constructed via `devmap.NewWarm`) satisfies this interface.
type DevMapClient interface {
	Status(ctx context.Context) (*devmap.Status, error)
	Blast(ctx context.Context, since string) (*devmap.Blast, error)
	Advanced(ctx context.Context, q devmap.AdvancedQuery) (devmap.AdvancedResult, error)
	Close() error
}

// EnsureBinaryOutsideRepo verifies that binPath is strictly outside repoRoot
// (after resolving symlinks) so untrusted repository checkouts cannot supply
// a trojanized `devmap` executable.
func EnsureBinaryOutsideRepo(repoRoot, binPath string) error {
	if strings.TrimSpace(binPath) == "" {
		return &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: "devmap binary path is empty",
		}
	}
	absRepo, err := filepath.Abs(repoRoot)
	if err != nil {
		return &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: "could not resolve repository root",
			Cause:   err,
		}
	}
	absBin, err := filepath.Abs(binPath)
	if err != nil {
		return &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: "could not resolve devmap binary path",
			Cause:   err,
		}
	}
	if realRepo, err := filepath.EvalSymlinks(absRepo); err == nil {
		absRepo = realRepo
	}
	if realBin, err := filepath.EvalSymlinks(absBin); err == nil {
		absBin = realBin
	}
	rel, err := filepath.Rel(absRepo, absBin)
	if err == nil && (rel == "." || (!strings.HasPrefix(rel, ".."+string(filepath.Separator)) && rel != "..")) {
		return &SliceError{
			Code:    ErrCodeBinaryInsideRepo,
			Message: fmt.Sprintf("refusing devmap binary %q inside untrusted repository checkout %q", binPath, repoRoot),
		}
	}
	return nil
}

// AssembleFromRepo runs the full PR context slicing pipeline against a local
// git repository using a warm `devmap` MCP stdio session (`devmap.NewWarm`).
func AssembleFromRepo(ctx context.Context, devmapBin, repoRoot string, opts Options) (*Slice, error) {
	if err := EnsureBinaryOutsideRepo(repoRoot, devmapBin); err != nil {
		return nil, err
	}
	if strings.TrimSpace(opts.BaseSHA) == "" {
		return nil, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: "BaseSHA is required",
		}
	}

	headSHA := opts.HeadSHA
	if headSHA == "" {
		git, err := proc.NewGitSession(repoRoot)
		if err != nil {
			return nil, &SliceError{
				Code:    ErrCodeDiffFailed,
				Message: "could not initialize git session to resolve HEAD",
				Cause:   err,
			}
		}
		resolved, err := gitrev.ResolveRevSession(ctx, git, "HEAD")
		if err != nil {
			return nil, &SliceError{
				Code:    ErrCodeDiffFailed,
				Message: "could not resolve HEAD commit SHA",
				Cause:   err,
			}
		}
		headSHA = resolved
	}
	opts.HeadSHA = headSHA

	diffRes, err := ExtractRangeDiff(ctx, repoRoot, opts.BaseSHA, headSHA)
	if err != nil {
		return nil, err
	}

	if opts.GrepSearcher == nil {
		if grepClient := devmap.ResolveLexicalFallbackClient(repoRoot); grepClient != nil {
			opts.GrepSearcher = grepClient
		}
	}

	client := devmap.NewWarm(devmapBin, repoRoot)
	defer func() { _ = client.Close() }()

	return Assemble(ctx, client, opts, diffRes)
}

// Assemble orchestrates `devmap blast`, unified diff hunk ranking, and bounded
// `QueryExplore` calls against client, verifying `Status.DBPath`,
// `Status.GenerationID`, and `HeadSHA` invariants fail-closed.
func Assemble(ctx context.Context, client DevMapClient, opts Options, diffRes devcouncil.DiffResult) (*Slice, error) {
	normOpts, err := normalizeOptions(opts)
	if err != nil {
		return nil, err
	}
	if client == nil {
		return nil, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: "devmap client is nil",
		}
	}
	if !diffRes.OK {
		return nil, &SliceError{
			Code:    ErrCodeDiffFailed,
			Message: fmt.Sprintf("diff extraction was not OK: %s", diffRes.Error),
		}
	}

	// Step 1: Capture baseline index identity before running `blast`.
	beforeBlast, err := client.Status(ctx)
	if err != nil {
		return nil, &SliceError{
			Code:    ErrCodeIndexUnavailable,
			Message: "failed to read devmap status before blast",
			Cause:   err,
		}
	}
	if err := validateSnapshotStatus(beforeBlast); err != nil {
		return nil, err
	}

	// Step 2: Run `devmap blast --since <BaseSHA>`.
	blast, err := client.Blast(ctx, normOpts.BaseSHA)
	if err != nil {
		return nil, &SliceError{
			Code:    ErrCodeBlastFailed,
			Message: "devmap blast failed",
			Cause:   err,
		}
	}
	if blast == nil {
		return nil, &SliceError{
			Code:    ErrCodeBlastFailed,
			Message: "devmap blast returned nil result",
		}
	}

	// Step 3: Verify index identity did not drift during `blast`.
	afterBlast, err := client.Status(ctx)
	if err != nil {
		return nil, &SliceError{
			Code:    ErrCodeIndexUnavailable,
			Message: "failed to read devmap status after blast",
			Cause:   err,
		}
	}
	if err := verifySameSnapshot(beforeBlast, afterBlast, "blast"); err != nil {
		return nil, err
	}

	// Step 4: Verify HeadSHA matches Blast.Head() fail-closed.
	gotHead := blast.Head()
	if gotHead == "" {
		return nil, &SliceError{
			Code:            ErrCodeHeadMismatch,
			Message:         fmt.Sprintf("devmap blast change %q does not carry a 40-hex head SHA", blast.Change),
			ExpectedHeadSHA: normOpts.HeadSHA,
		}
	}
	if normOpts.HeadSHA != "" && gotHead != normOpts.HeadSHA {
		return nil, &SliceError{
			Code:            ErrCodeHeadMismatch,
			Message:         fmt.Sprintf("devmap blast head SHA %q does not match expected %q", gotHead, normOpts.HeadSHA),
			ExpectedHeadSHA: normOpts.HeadSHA,
			ActualHeadSHA:   gotHead,
		}
	}

	identity := IndexIdentity{
		DBPath:       beforeBlast.DBPath,
		GenerationID: beforeBlast.GenerationID,
		HeadSHA:      gotHead,
	}

	completeness := GraphCompleteness{
		BlastComplete: true,
	}
	mergeStatusCompleteness(&completeness, beforeBlast)
	mergeBlastCompleteness(&completeness, blast)

	// Step 5: Parse unified diff hunks and rank Blast.Seeds by changed-line count.
	hunks := ParseUnifiedDiff(diffRes.UnifiedDiff)
	rankedSeeds := RankSeeds(blast.Seeds, hunks)
	orderedHunks := orderHunksBySeedRank(hunks, rankedSeeds)

	// Step 6: Cap `QueryExplore` calls at MaxExploreCalls.
	exploreCount := len(rankedSeeds)
	var omittedNames []string
	if exploreCount > normOpts.MaxExploreCalls {
		exploreCount = normOpts.MaxExploreCalls
		for _, omitted := range rankedSeeds[exploreCount:] {
			omittedNames = append(omittedNames, omitted.QualifiedName)
		}
	}

	exploreSummary := ExploreSummary{
		Attempted:    exploreCount,
		Cap:          normOpts.MaxExploreCalls,
		TotalSeeds:   len(rankedSeeds),
		OmittedSeeds: len(rankedSeeds) - exploreCount,
	}

	// Step 7: Issue bounded `QueryExplore` calls and verify index identity on every call.
	var (
		allDefs       []SymbolDefinition
		allCallers    []CallerSnippet
		withheldPaths []string
	)
	for _, f := range diffRes.Files {
		if f.Withheld != "" || policy.SecretPathSpelling(f.Path) {
			withheldPaths = append(withheldPaths, f.Path)
		}
	}

	var completenessEnvelopes []devmap.DevMapCompletenessEnvelope
	completenessEnvelopes = append(completenessEnvelopes, devmap.CompletenessEnvelopeFromStatus(beforeBlast))
	completenessEnvelopes = append(completenessEnvelopes, devmap.CompletenessEnvelopeFromBlast(blast))
	if exploreSummary.OmittedSeeds > 0 {
		completenessEnvelopes = append(completenessEnvelopes, devmap.DevMapCompletenessEnvelope{
			SchemaVersion:   devmap.CompletenessEnvelopeSchemaVersion,
			Truncated:       true,
			DegradedReasons: []string{"explore_seeds_omitted"},
		})
	}
	if diffRes.Truncated {
		completenessEnvelopes = append(completenessEnvelopes, devmap.DevMapCompletenessEnvelope{
			SchemaVersion:   devmap.CompletenessEnvelopeSchemaVersion,
			Truncated:       true,
			DegradedReasons: []string{"diff_truncated"},
		})
	}

	for i := 0; i < exploreCount; i++ {
		seed := rankedSeeds[i]
		res, err := client.Advanced(ctx, devmap.AdvancedQuery{
			Kind:          devmap.QueryExplore,
			Query:         seed.QualifiedName,
			Depth:         normOpts.ExploreDepth,
			Budget:        normOpts.ExploreBudget,
			MinConfidence: normOpts.MinConfidence,
		})
		if err != nil {
			return nil, &SliceError{
				Code:    ErrCodeExploreFailed,
				Message: fmt.Sprintf("devmap explore failed for seed %q", seed.QualifiedName),
				Cause:   err,
			}
		}
		if err := verifySameSnapshot(beforeBlast, res.Index, fmt.Sprintf("explore(%s)", seed.QualifiedName)); err != nil {
			return nil, err
		}
		mergeStatusCompleteness(&completeness, res.Index)
		completenessEnvelopes = append(completenessEnvelopes, devmap.CompletenessEnvelopeFromAdvancedResult(res))

		defs, callers, withheld, expComp, err := decodeExplorePayload(res.Data)
		if err != nil {
			return nil, &SliceError{
				Code:    ErrCodeExploreFailed,
				Message: fmt.Sprintf("failed to decode explore payload for seed %q", seed.QualifiedName),
				Cause:   err,
			}
		}
		mergeExploreCompleteness(&completeness, expComp)
		allDefs = append(allDefs, defs...)
		allCallers = append(allCallers, callers...)
		withheldPaths = append(withheldPaths, withheld...)
	}

	// Step 8: Deduplicate and pack within TokenBudget, then attach the shared
	// completeness envelope and optional bounded dcgrep lexical fallback.
	slice := Pack(
		normOpts.TokenBudget,
		identity,
		orderedHunks,
		allDefs,
		allCallers,
		exploreSummary,
		diffRes.Truncated,
		withheldPaths,
		omittedNames,
		completeness,
	)
	mergedEnv := devmap.MergeCompletenessEnvelopes(completenessEnvelopes...)
	slice.CompletenessEnvelope = mergedEnv
	if mergedEnv.IsWalkIncomplete() && opts.GrepSearcher != nil {
		queries := make([]string, 0, len(rankedSeeds))
		for _, s := range rankedSeeds {
			queries = append(queries, s.QualifiedName)
		}
		slice.LexicalFallback = devmap.AnnotateLexicalFallback(
			ctx,
			opts.GrepSearcher,
			mergedEnv,
			queries,
			opts.LexicalFallback,
		)
	}
	return slice, nil
}

// RankSeeds deduplicates Blast.Seeds and ranks them deterministically by
// changed-line count overlapping each seed's [StartLine, EndLine] span.
func RankSeeds(seeds []devmap.BlastSeed, hunks []DiffHunk) []RankedSeed {
	hunksByFile := make(map[string][]DiffHunk)
	fileChangedLines := make(map[string]int)
	for _, h := range hunks {
		hunksByFile[h.FilePath] = append(hunksByFile[h.FilePath], h)
		fileChangedLines[h.FilePath] += h.Additions + h.Deletions
	}

	seen := make(map[string]struct{}, len(seeds))
	ranked := make([]RankedSeed, 0, len(seeds))
	for _, s := range seeds {
		key := s.FilePath + "\x00" + s.QualifiedName
		if _, dup := seen[key]; dup {
			continue
		}
		seen[key] = struct{}{}
		changed := countSeedChangedLines(s, hunksByFile[s.FilePath], fileChangedLines[s.FilePath])
		ranked = append(ranked, RankedSeed{
			FilePath:      s.FilePath,
			QualifiedName: s.QualifiedName,
			StartLine:     s.StartLine,
			EndLine:       s.EndLine,
			ChangedLines:  changed,
		})
	}

	sort.Slice(ranked, func(i, j int) bool {
		if ranked[i].ChangedLines != ranked[j].ChangedLines {
			return ranked[i].ChangedLines > ranked[j].ChangedLines
		}
		if ranked[i].FilePath != ranked[j].FilePath {
			return ranked[i].FilePath < ranked[j].FilePath
		}
		if ranked[i].StartLine != ranked[j].StartLine {
			return ranked[i].StartLine < ranked[j].StartLine
		}
		return ranked[i].QualifiedName < ranked[j].QualifiedName
	})
	return ranked
}

func countSeedChangedLines(seed devmap.BlastSeed, fileHunks []DiffHunk, fallbackFileTotal int) int {
	if len(fileHunks) == 0 {
		return 0
	}
	if seed.StartLine <= 0 || seed.EndLine < seed.StartLine {
		return fallbackFileTotal
	}
	total := 0
	for _, h := range fileHunks {
		hStart := h.NewStart
		hEnd := h.NewStart + h.NewCount - 1
		if h.NewCount == 0 {
			// Pure deletion hunk anchored at NewStart.
			hEnd = hStart
		}
		if hEnd < seed.StartLine || hStart > seed.EndLine {
			continue
		}
		// Count exact '+' lines falling inside [StartLine, EndLine], plus
		// deletions anchored inside the span.
		newLine := h.NewStart
		for _, raw := range strings.Split(h.Body, "\n") {
			switch {
			case strings.HasPrefix(raw, "+") && !strings.HasPrefix(raw, "+++"):
				if newLine >= seed.StartLine && newLine <= seed.EndLine {
					total++
				}
				newLine++
			case strings.HasPrefix(raw, "-") && !strings.HasPrefix(raw, "---"):
				if newLine >= seed.StartLine && newLine <= seed.EndLine {
					total++
				}
			case strings.HasPrefix(raw, " "):
				newLine++
			}
		}
	}
	return total
}

func orderHunksBySeedRank(hunks []DiffHunk, rankedSeeds []RankedSeed) []DiffHunk {
	if len(hunks) == 0 {
		return nil
	}
	fileBestRank := make(map[string]int, len(rankedSeeds))
	for i, s := range rankedSeeds {
		rank := i + 1
		if existing, ok := fileBestRank[s.FilePath]; !ok || rank < existing {
			fileBestRank[s.FilePath] = rank
		}
	}
	ordered := make([]DiffHunk, len(hunks))
	copy(ordered, hunks)
	for i := range ordered {
		ordered[i].SeedRank = fileBestRank[ordered[i].FilePath]
	}

	sort.SliceStable(ordered, func(i, j int) bool {
		ri, rj := ordered[i].SeedRank, ordered[j].SeedRank
		// Hunks belonging to ranked seeds come first (lower rank = higher priority),
		// followed by remaining non-seed files ordered by changed-line density.
		if (ri > 0) != (rj > 0) {
			return ri > 0
		}
		if ri != rj {
			return ri < rj
		}
		ci := ordered[i].Additions + ordered[i].Deletions
		cj := ordered[j].Additions + ordered[j].Deletions
		if ci != cj {
			return ci > cj
		}
		if ordered[i].FilePath != ordered[j].FilePath {
			return ordered[i].FilePath < ordered[j].FilePath
		}
		return ordered[i].NewStart < ordered[j].NewStart
	})
	return ordered
}

func normalizeOptions(opts Options) (Options, error) {
	if strings.TrimSpace(opts.BaseSHA) == "" || !gitrev.IsRefToken(opts.BaseSHA) {
		return Options{}, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: fmt.Sprintf("invalid BaseSHA %q", opts.BaseSHA),
		}
	}
	if opts.HeadSHA != "" && !gitrev.IsSHA40(opts.HeadSHA) {
		return Options{}, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: fmt.Sprintf("HeadSHA must be a 40-hex commit SHA, got %q", opts.HeadSHA),
		}
	}
	if opts.TokenBudget < 0 {
		return Options{}, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: fmt.Sprintf("TokenBudget must be positive, got %d", opts.TokenBudget),
		}
	}
	if opts.TokenBudget == 0 {
		opts.TokenBudget = DefaultTokenBudget
	}
	if opts.MaxExploreCalls < 0 || opts.MaxExploreCalls > HardMaxExploreCalls {
		return Options{}, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: fmt.Sprintf("MaxExploreCalls must be in 0..%d, got %d", HardMaxExploreCalls, opts.MaxExploreCalls),
		}
	}
	if opts.MaxExploreCalls == 0 {
		opts.MaxExploreCalls = DefaultMaxExploreCalls
	}
	if opts.ExploreDepth < 0 || opts.ExploreDepth > 64 {
		return Options{}, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: fmt.Sprintf("ExploreDepth must be in 0..64, got %d", opts.ExploreDepth),
		}
	}
	if opts.ExploreDepth == 0 {
		opts.ExploreDepth = DefaultExploreDepth
	}
	if opts.ExploreBudget < 0 {
		return Options{}, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: fmt.Sprintf("ExploreBudget must be non-negative, got %d", opts.ExploreBudget),
		}
	}
	if opts.ExploreBudget == 0 {
		perCall := opts.TokenBudget / max(opts.MaxExploreCalls, 1)
		if perCall < DefaultMinExploreBudget {
			perCall = DefaultMinExploreBudget
		}
		if perCall > opts.TokenBudget {
			perCall = opts.TokenBudget
		}
		opts.ExploreBudget = perCall
	}
	if opts.MinConfidence < 0 || opts.MinConfidence > 1 {
		return Options{}, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: fmt.Sprintf("MinConfidence must be in 0..1, got %g", opts.MinConfidence),
		}
	}
	return opts, nil
}

func validateSnapshotStatus(s *devmap.Status) error {
	if s == nil {
		return &SliceError{
			Code:    ErrCodeIndexUnavailable,
			Message: "devmap status is nil",
		}
	}
	if strings.TrimSpace(s.DBPath) == "" || s.GenerationID <= 0 {
		return &SliceError{
			Code:               ErrCodeIndexUnavailable,
			Message:            fmt.Sprintf("devmap status lacks concrete snapshot identity (db_path=%q, generation_id=%d)", s.DBPath, s.GenerationID),
			ActualDBPath:       s.DBPath,
			ActualGenerationID: s.GenerationID,
		}
	}
	return nil
}

func verifySameSnapshot(expected, actual *devmap.Status, step string) error {
	if err := validateSnapshotStatus(actual); err != nil {
		return err
	}
	if actual.DBPath != expected.DBPath || actual.GenerationID != expected.GenerationID {
		return &SliceError{
			Code:                 ErrCodeIndexDrift,
			Message:              fmt.Sprintf("devmap index identity changed during %s (expected db=%q gen=%d; got db=%q gen=%d)", step, expected.DBPath, expected.GenerationID, actual.DBPath, actual.GenerationID),
			ExpectedDBPath:       expected.DBPath,
			ActualDBPath:         actual.DBPath,
			ExpectedGenerationID: expected.GenerationID,
			ActualGenerationID:   actual.GenerationID,
		}
	}
	return nil
}

func mergeStatusCompleteness(gc *GraphCompleteness, st *devmap.Status) {
	if gc == nil || st == nil {
		return
	}
	if !st.IsFresh {
		gc.ExploreStale = true
		gc.Reasons = append(gc.Reasons, "explore:stale")
	}
	if st.DegradedReason != nil {
		if reason := strings.TrimSpace(*st.DegradedReason); reason != "" {
			gc.ExploreDegraded = append(gc.ExploreDegraded, reason)
			gc.Reasons = append(gc.Reasons, "explore:degraded:"+reason)
		}
	}
}

func mergeBlastCompleteness(gc *GraphCompleteness, blast *devmap.Blast) {
	if gc == nil || blast == nil {
		return
	}
	classification := blast.ClassifyCompleteness()
	if classification.UnattributedMismatch {
		gc.BlastComplete = false
		gc.BlastUnattributedMismatch = true
		gc.BlastSignals = append(gc.BlastSignals, "unattributed_mismatch")
		gc.Reasons = append(gc.Reasons, "blast:unattributed_mismatch")
	}
	for _, sig := range classification.Signals {
		switch sig.Class {
		case devmap.BlastSignalCapLimit,
			devmap.BlastSignalNoPostImageOther,
			devmap.BlastSignalHardFailure:
			gc.BlastComplete = false
			label := string(sig.Kind)
			if (sig.Kind == devmap.BlastSignalKindUnknownUnavailable ||
				sig.Kind == devmap.BlastSignalKindUnknownUnattributed) &&
				strings.TrimSpace(sig.RawKind) != "" {
				label += ":" + strings.TrimSpace(sig.RawKind)
			}
			gc.BlastSignals = append(gc.BlastSignals, label)
			gc.Reasons = append(gc.Reasons, "blast:"+label)
		}
	}
}

func mergeExploreCompleteness(gc *GraphCompleteness, exp exploreCompleteness) {
	if gc == nil {
		return
	}
	if exp.WalkIncomplete {
		gc.ExploreWalkIncomplete = true
		gc.Reasons = append(gc.Reasons, "explore:walk_incomplete")
	}
	if exp.Truncated {
		gc.ExploreTruncated = true
		gc.Reasons = append(gc.Reasons, "explore:truncated")
	}
	if exp.Hidden > 0 {
		gc.ExploreHidden += exp.Hidden
		gc.Reasons = append(gc.Reasons, "explore:hidden")
	}
	if exp.Stale {
		gc.ExploreStale = true
		gc.Reasons = append(gc.Reasons, "explore:stale")
	}
	for _, d := range exp.Degraded {
		gc.ExploreDegraded = append(gc.ExploreDegraded, d)
		gc.Reasons = append(gc.Reasons, "explore:degraded:"+d)
	}
}

type exploreCompleteness struct {
	WalkIncomplete bool
	Truncated      bool
	Hidden         int
	Stale          bool
	Degraded       []string
}

type wireWalkIncomplete string

func (w *wireWalkIncomplete) UnmarshalJSON(data []byte) error {
	trimmed := strings.TrimSpace(string(data))
	if trimmed == "" || trimmed == "null" {
		*w = ""
		return nil
	}
	var s string
	if err := json.Unmarshal(data, &s); err == nil {
		*w = wireWalkIncomplete(strings.TrimSpace(s))
		return nil
	}
	var b bool
	if err := json.Unmarshal(data, &b); err == nil {
		if b {
			*w = "walk_incomplete"
		} else {
			*w = ""
		}
		return nil
	}
	return fmt.Errorf("invalid walk_incomplete value: %s", trimmed)
}

type wireDegraded []string

func (d *wireDegraded) UnmarshalJSON(data []byte) error {
	trimmed := strings.TrimSpace(string(data))
	if trimmed == "" || trimmed == "null" {
		*d = nil
		return nil
	}
	var list []string
	if err := json.Unmarshal(data, &list); err == nil {
		var out []string
		for _, item := range list {
			if s := strings.TrimSpace(item); s != "" {
				out = append(out, s)
			}
		}
		*d = out
		return nil
	}
	var single string
	if err := json.Unmarshal(data, &single); err == nil {
		if s := strings.TrimSpace(single); s != "" {
			*d = []string{s}
		} else {
			*d = nil
		}
		return nil
	}
	var b bool
	if err := json.Unmarshal(data, &b); err == nil {
		if b {
			*d = []string{"degraded"}
		} else {
			*d = nil
		}
		return nil
	}
	return fmt.Errorf("invalid degraded value: %s", trimmed)
}

type wireSourceFreshness struct {
	Fresh  *bool  `json:"fresh"`
	Reason string `json:"reason"`
}

type wireExploreCompleteness struct {
	WalkIncomplete  wireWalkIncomplete   `json:"walk_incomplete"`
	Truncated       bool                 `json:"truncated"`
	Hidden          int                  `json:"hidden"`
	Stale           bool                 `json:"stale"`
	Degraded        wireDegraded         `json:"degraded"`
	SourceFreshness *wireSourceFreshness `json:"source_freshness"`
}

func (w wireExploreCompleteness) collectInto(out *exploreCompleteness) {
	if strings.TrimSpace(string(w.WalkIncomplete)) != "" {
		out.WalkIncomplete = true
	}
	if w.Truncated {
		out.Truncated = true
	}
	if w.Hidden > 0 {
		out.Hidden += w.Hidden
	}
	if w.Stale || (w.SourceFreshness != nil && w.SourceFreshness.Fresh != nil && !*w.SourceFreshness.Fresh) {
		out.Stale = true
	}
	if len(w.Degraded) > 0 {
		out.Degraded = append(out.Degraded, w.Degraded...)
	}
}

// wireExploreReport matches the JSON output of `devmap explore --json`.
type wireExploreReport struct {
	wireExploreCompleteness
	Definitions struct {
		wireExploreCompleteness
		Items []wireExploreDefinition `json:"items"`
	} `json:"definitions"`
	BlastRadius struct {
		Layers struct {
			wireExploreCompleteness
		} `json:"layers"`
	} `json:"blast_radius"`
}

type wireExploreDefinition struct {
	ID                 string `json:"id"`
	SymbolName         string `json:"symbol_name"`
	QualifiedName      string `json:"qualified_name"`
	FilePath           string `json:"file_path"`
	Kind               string `json:"kind"`
	Span               [2]int `json:"span"`
	Source             string `json:"source"`
	SourceOmittedBytes int    `json:"source_omitted_bytes"`
	Withheld           string `json:"withheld"`
	Callers            struct {
		wireExploreCompleteness
		Items []wireResolvedEdge `json:"items"`
	} `json:"callers"`
	Callees struct {
		wireExploreCompleteness
		Items []wireResolvedEdge `json:"items"`
	} `json:"callees"`
}

type wireResolvedEdge struct {
	SourceFile   string  `json:"source_file"`
	SourceSymbol string  `json:"source_symbol"`
	TargetFile   string  `json:"target_file"`
	TargetSymbol string  `json:"target_symbol"`
	EdgeKind     string  `json:"edge_kind"`
	Confidence   float64 `json:"confidence"`
	Snippet      string  `json:"snippet,omitempty"`
}

func decodeExplorePayload(raw json.RawMessage) ([]SymbolDefinition, []CallerSnippet, []string, exploreCompleteness, error) {
	var report wireExploreReport
	if err := json.Unmarshal(raw, &report); err != nil {
		return nil, nil, nil, exploreCompleteness{}, err
	}
	var comp exploreCompleteness
	report.wireExploreCompleteness.collectInto(&comp)
	report.Definitions.wireExploreCompleteness.collectInto(&comp)
	report.BlastRadius.Layers.wireExploreCompleteness.collectInto(&comp)

	defs := make([]SymbolDefinition, 0, len(report.Definitions.Items))
	var callers []CallerSnippet
	var withheld []string

	for _, item := range report.Definitions.Items {
		item.Callers.wireExploreCompleteness.collectInto(&comp)
		item.Callees.wireExploreCompleteness.collectInto(&comp)

		isSecret := item.Withheld != "" || policy.SecretPathSpelling(item.FilePath)
		def := SymbolDefinition{
			ID:                 item.ID,
			SymbolName:         item.SymbolName,
			QualifiedName:      item.QualifiedName,
			FilePath:           item.FilePath,
			Kind:               item.Kind,
			StartLine:          item.Span[0],
			EndLine:            item.Span[1],
			SourceOmittedBytes: item.SourceOmittedBytes,
		}
		if def.QualifiedName == "" {
			def.QualifiedName = item.SymbolName
		}
		if isSecret {
			def.Withheld = item.Withheld
			if def.Withheld == "" {
				def.Withheld = policy.WithheldSecretPath
			}
			def.Source = ""
			withheld = append(withheld, item.FilePath)
		} else {
			def.Source = item.Source
		}
		def.Tokens = estimateDefTokens(def)
		defs = append(defs, def)

		for _, edge := range item.Callers.Items {
			snippet := edge.Snippet
			if policy.SecretPathSpelling(edge.SourceFile) {
				snippet = ""
				withheld = append(withheld, edge.SourceFile)
			}
			c := CallerSnippet{
				SourceFile:   edge.SourceFile,
				SourceSymbol: edge.SourceSymbol,
				TargetFile:   edge.TargetFile,
				TargetSymbol: edge.TargetSymbol,
				EdgeKind:     edge.EdgeKind,
				Confidence:   edge.Confidence,
				Snippet:      snippet,
			}
			c.Tokens = estimateCallerTokens(c)
			callers = append(callers, c)
		}
	}

	// Deterministic caller ordering: confidence desc, source_file asc, source_symbol asc.
	sort.SliceStable(callers, func(i, j int) bool {
		if callers[i].Confidence != callers[j].Confidence {
			return callers[i].Confidence > callers[j].Confidence
		}
		if callers[i].SourceFile != callers[j].SourceFile {
			return callers[i].SourceFile < callers[j].SourceFile
		}
		if callers[i].SourceSymbol != callers[j].SourceSymbol {
			return callers[i].SourceSymbol < callers[j].SourceSymbol
		}
		return callers[i].TargetSymbol < callers[j].TargetSymbol
	})

	comp.Degraded = uniqueSortedStrings(comp.Degraded)
	return defs, callers, withheld, comp, nil
}
