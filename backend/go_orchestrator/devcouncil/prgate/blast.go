package prgate

import (
	"fmt"
	"path"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

// Blast error, degraded, and notice codes (fixed vocabulary).
const (
	BlastErrUnavailable          = "blast_unavailable"
	BlastErrHeadMismatch         = "blast_head_mismatch"
	BlastErrUnattributedMismatch = "blast_unattributed_mismatch"
	BlastErrInvalidPath          = "blast_invalid_path"

	BlastDegFileNotIndexed     = "blast_file_not_indexed"
	BlastDegFileRenamed        = "blast_file_renamed"
	BlastDegFileDeleted        = "blast_file_deleted"
	BlastDegBasisMismatch      = "blast_basis_mismatch"
	BlastDegContentUnavailable = "blast_content_unavailable"
	BlastDegBeyondEndOfFile    = "blast_beyond_end_of_file"
	BlastDegPartialCoverage    = "blast_partial_coverage"
	BlastDegUnknownUnavailable = "blast_unknown_unavailable"
	BlastDegUnknownUnattrib    = "blast_unknown_unattributed"
	// BlastDegResultTruncated: devmap cut lists out of its answer to fit a
	// JSON byte budget. Not a completeness gap the incomplete-blast waiver
	// covers: the walk may have finished, but the gate did not receive it.
	BlastDegResultTruncated = "blast_result_truncated"

	BlastNoticeImpactIncomplete   = "blast_impact_incomplete"
	BlastNoticeTestsIncomplete    = "blast_affected_tests_incomplete"
	BlastNoticeOwnersUnavailable  = "blast_owners_unavailable"
	BlastNoticeOutsideEverySymbol = "blast_outside_every_symbol"
	BlastNoticeNoPostImageLines   = "blast_no_post_image_lines"

	// WithheldSecretSymbol replaces symbol names belonging to secret-spelling paths.
	WithheldSecretSymbol = "[withheld-secret-symbol]"
)

// NormalizeBlastDetail validates and normalizes the `--blast-detail` disclosure
// tier. Empty input defaults to `paths`.
func NormalizeBlastDetail(raw string) (string, error) {
	v := strings.ToLower(strings.TrimSpace(raw))
	if v == "" {
		return BlastDetailPaths, nil
	}
	switch v {
	case BlastDetailPaths, BlastDetailSymbols:
		return v, nil
	default:
		return "", fmt.Errorf("invalid --blast-detail %q (expected %s or %s)", raw, BlastDetailPaths, BlastDetailSymbols)
	}
}

func checkBlastModulePath(p string) error {
	if p == "." {
		return nil
	}
	return gitrev.CheckRepoPath(p)
}

// BlastOptions controls optional policy overrides for QualifyBlastWithOptions.
type BlastOptions struct {
	// AllowIncompleteBlast downgrades the four blast completeness gaps
	// (impact_incomplete, affected_tests_incomplete, outside_every_symbol,
	// no_post_image_lines) from Degraded to Notices. Must only be set from
	// trusted CLI/workflow configuration, never from the PR tree.
	AllowIncompleteBlast bool
	// Detail controls whether symbol names are kept (BlastDetailSymbols) or
	// withheld to file/module granularity (BlastDetailPaths, the default).
	Detail string
}

// QualifyBlast validates a DevMap blast result against headSHA and classifies
// every completeness signal according to the fail-closed PR Gate contract:
//
//   - Decode/invocation failure, Head() != headSHA, invalid repository paths,
//     or change_unattributed/unattributed list disagreement -> Error.
//   - owners_unavailable -> Notices only (ownership data is not required).
//   - binary no_post_image_lines -> Notices only (binaries carry no symbols).
//   - impact_incomplete, affected_tests_incomplete, outside_every_symbol,
//     other no_post_image_lines -> Degraded by default (Notices only when
//     AllowIncompleteBlast is set via QualifyBlastWithOptions or
//     QualifyBlastWithMapOptions).
//   - file_not_indexed, file_renamed, deleted no_post_image_lines,
//     basis_mismatch, content_unavailable, beyond_end_of_file, or any unknown
//     unavailable/unattributed kind -> Degraded.
//   - Owner.Email is NEVER carried into BlastQualification.
//   - Secret-spelling paths are withheld via redactSecretPath, and symbol
//     names under them become WithheldSecretSymbol.
//   - Owner names are never copied to egress structs either (at most OwnerCount).
//   - Seed and impacted symbol slices are populated ONLY when Detail ==
//     BlastDetailSymbols.
func QualifyBlast(blast *devmap.Blast, blastErr error, headSHA string) BlastQualification {
	return QualifyBlastWithMapOptions(blast, blastErr, headSHA, nil, BlastOptions{})
}

// QualifyBlastWithOptions validates a DevMap blast result against headSHA using
// the provided trusted BlastOptions and directory-based subsystem fallback.
func QualifyBlastWithOptions(blast *devmap.Blast, blastErr error, headSHA string, opts BlastOptions) BlastQualification {
	return QualifyBlastWithMapOptions(blast, blastErr, headSHA, nil, opts)
}

// QualifyBlastWithDetail validates a DevMap blast result against headSHA with
// the given --blast-detail privacy mode.
func QualifyBlastWithDetail(blast *devmap.Blast, blastErr error, headSHA, detail string) BlastQualification {
	return QualifyBlastWithMapOptions(blast, blastErr, headSHA, nil, BlastOptions{Detail: detail})
}

// QualifyBlastWithMap validates a DevMap blast result against headSHA, maps
// ChangedFiles, Seeds, and Impacted symbols to deterministic DevMap subsystems
// and architectural layers (using m when available, or directory/layer fallback
// otherwise), and classifies completeness signals fail-closed.
func QualifyBlastWithMap(blast *devmap.Blast, blastErr error, headSHA string, m *repomap.Map) BlastQualification {
	return QualifyBlastWithMapOptions(blast, blastErr, headSHA, m, BlastOptions{})
}

// QualifyBlastWithMapOptions is QualifyBlastWithMap with trusted BlastOptions.
func QualifyBlastWithMapOptions(blast *devmap.Blast, blastErr error, headSHA string, m *repomap.Map, opts BlastOptions) BlastQualification {
	normDetail, detailErr := NormalizeBlastDetail(opts.Detail)
	if detailErr != nil {
		normDetail = BlastDetailPaths
	}
	q := BlastQualification{
		Detail:        normDetail,
		AffectedTests: []string{},
		Degraded:      []DegradedItem{},
		Notices:       []NoticeItem{},
	}
	if blastErr != nil || blast == nil {
		q.Error = true
		q.ErrorCode = BlastErrUnavailable
		return q
	}

	gotHead := blast.Head()
	q.HeadSHA = gotHead
	if gotHead == "" || !gitrev.IsSHA40(headSHA) || gotHead != headSHA {
		q.Error = true
		q.ErrorCode = BlastErrHeadMismatch
		return q
	}

	// Validate every repository path in the blast payload before trusting it.
	for _, f := range blast.ChangedFiles {
		if err := gitrev.CheckRepoPath(f.Path); err != nil {
			q.Error = true
			q.ErrorCode = BlastErrInvalidPath
			return q
		}
	}
	for _, s := range blast.Seeds {
		if err := gitrev.CheckRepoPath(s.FilePath); err != nil {
			q.Error = true
			q.ErrorCode = BlastErrInvalidPath
			return q
		}
	}
	for _, im := range blast.Impacted {
		if err := gitrev.CheckRepoPath(im.FilePath); err != nil {
			q.Error = true
			q.ErrorCode = BlastErrInvalidPath
			return q
		}
	}
	for _, f := range blast.Files {
		if err := gitrev.CheckRepoPath(f.Path); err != nil {
			q.Error = true
			q.ErrorCode = BlastErrInvalidPath
			return q
		}
	}
	for _, m := range blast.Modules {
		if err := checkBlastModulePath(m.Path); err != nil {
			q.Error = true
			q.ErrorCode = BlastErrInvalidPath
			return q
		}
	}
	for _, t := range blast.Tests {
		if err := gitrev.CheckRepoPath(t.Path); err != nil {
			q.Error = true
			q.ErrorCode = BlastErrInvalidPath
			return q
		}
	}
	for _, u := range blast.Unattributed {
		if err := gitrev.CheckRepoPath(u.Path); err != nil {
			q.Error = true
			q.ErrorCode = BlastErrInvalidPath
			return q
		}
		if u.From != "" {
			if err := gitrev.CheckRepoPath(u.From); err != nil {
				q.Error = true
				q.ErrorCode = BlastErrInvalidPath
				return q
			}
		}
	}

	// Check change_unattributed consistency against the unattributed list.
	hasChangeUnattrib := false
	for _, u := range blast.Unavailable {
		if u.Kind == "change_unattributed" {
			hasChangeUnattrib = true
			break
		}
	}
	if hasChangeUnattrib != (len(blast.Unattributed) > 0) {
		q.Error = true
		q.ErrorCode = BlastErrUnattributedMismatch
		return q
	}

	q.Available = true
	q.Complete = blast.Complete
	q.ChangedFilesCount = len(blast.ChangedFiles)
	q.SeedsCount = len(blast.Seeds)
	q.ImpactedCount = len(blast.Impacted)
	q.OwnerCount = len(blast.Owners)
	q.UnattributedCount = len(blast.Unattributed)

	q.AffectedSubsystems, q.AffectedLayers = summarizeBlastSubsystems(blast, m)
	for _, s := range blast.Seeds {
		if s.ChangedLines > 0 {
			q.ChangedLinesTotal += s.ChangedLines
		}
		if s.DeletionOnly {
			q.DeletionOnlySeeds++
		}
	}

	// Deduplicate affected tests by redacted path, keeping the shortest distance.
	testDist := make(map[string]int, len(blast.Tests))
	rawTests := make(map[string]struct{}, len(blast.Tests))
	for _, t := range blast.Tests {
		if _, seen := rawTests[t.Path]; !seen {
			rawTests[t.Path] = struct{}{}
			q.allAffectedTests = append(q.allAffectedTests, t.Path)
		}
		p := redactSecretPath(t.Path)
		if prev, exists := testDist[p]; !exists || t.Distance < prev {
			testDist[p] = t.Distance
		}
	}
	testDetails := make([]BlastTestItem, 0, len(testDist))
	for p, d := range testDist {
		q.AffectedTests = append(q.AffectedTests, p)
		testDetails = append(testDetails, BlastTestItem{Path: p, Distance: d})
	}
	sort.Strings(q.AffectedTests)
	sort.Strings(q.allAffectedTests)
	if len(q.AffectedTests) > MaxMarkdownRows {
		q.AffectedTests = q.AffectedTests[:MaxMarkdownRows]
	}
	sort.Slice(testDetails, func(i, j int) bool {
		if testDetails[i].Distance != testDetails[j].Distance {
			return testDetails[i].Distance < testDetails[j].Distance
		}
		return testDetails[i].Path < testDetails[j].Path
	})
	if len(testDetails) > MaxBlastTests {
		testDetails = testDetails[:MaxBlastTests]
	}
	if len(testDetails) > 0 {
		q.AffectedTestDetails = testDetails
	}

	// Retain bounded, deterministically sorted impacted modules (with test_signal).
	if len(blast.Modules) > 0 {
		mods := make([]BlastModuleItem, 0, len(blast.Modules))
		for _, m := range blast.Modules {
			sig := m.TestSignal
			if sig == "" {
				sig = "unavailable"
			}
			mods = append(mods, BlastModuleItem{
				Path:            redactSecretPath(m.Path),
				Files:           m.Files,
				Symbols:         m.Symbols,
				NearestDistance: m.NearestDistance,
				Changed:         m.Changed,
				TestSignal:      sig,
			})
		}
		sort.Slice(mods, func(i, j int) bool {
			if mods[i].NearestDistance != mods[j].NearestDistance {
				return mods[i].NearestDistance < mods[j].NearestDistance
			}
			if mods[i].Path != mods[j].Path {
				return mods[i].Path < mods[j].Path
			}
			if mods[i].Symbols != mods[j].Symbols {
				return mods[i].Symbols > mods[j].Symbols
			}
			if mods[i].Files != mods[j].Files {
				return mods[i].Files > mods[j].Files
			}
			if mods[i].Changed != mods[j].Changed {
				return mods[i].Changed
			}
			return mods[i].TestSignal < mods[j].TestSignal
		})
		q.ImpactedModulesCount = len(mods)
		if len(mods) > MaxBlastModules {
			mods = mods[:MaxBlastModules]
		}
		q.ImpactedModules = mods
	}

	// Retain bounded, deterministically sorted impacted files.
	if len(blast.Files) > 0 {
		files := make([]BlastFileItem, 0, len(blast.Files))
		for _, f := range blast.Files {
			files = append(files, BlastFileItem{
				Path:            redactSecretPath(f.Path),
				Symbols:         f.Symbols,
				NearestDistance: f.NearestDistance,
				Changed:         f.Changed,
			})
		}
		sort.Slice(files, func(i, j int) bool {
			if files[i].NearestDistance != files[j].NearestDistance {
				return files[i].NearestDistance < files[j].NearestDistance
			}
			if files[i].Path != files[j].Path {
				return files[i].Path < files[j].Path
			}
			if files[i].Symbols != files[j].Symbols {
				return files[i].Symbols > files[j].Symbols
			}
			return files[i].Changed && !files[j].Changed
		})
		q.ImpactedFilesCount = len(files)
		if len(files) > MaxBlastFiles {
			files = files[:MaxBlastFiles]
		}
		q.ImpactedFiles = files
	}

	// Symbol details are opt-in only (--blast-detail=symbols).
	if normDetail == BlastDetailSymbols {
		if len(blast.Seeds) > 0 {
			seeds := make([]BlastSeedItem, 0, len(blast.Seeds))
			for _, s := range blast.Seeds {
				fp := redactSecretPath(s.FilePath)
				qn := s.QualifiedName
				if policy.SecretPathSpelling(s.FilePath) {
					qn = WithheldSecretSymbol
				}
				seeds = append(seeds, BlastSeedItem{
					QualifiedName: qn,
					FilePath:      fp,
					StartLine:     s.StartLine,
					EndLine:       s.EndLine,
					ChangedLines:  s.ChangedLines,
					DeletionOnly:  s.DeletionOnly,
				})
			}
			sort.Slice(seeds, func(i, j int) bool {
				if seeds[i].ChangedLines != seeds[j].ChangedLines {
					return seeds[i].ChangedLines > seeds[j].ChangedLines
				}
				if seeds[i].QualifiedName != seeds[j].QualifiedName {
					return seeds[i].QualifiedName < seeds[j].QualifiedName
				}
				if seeds[i].FilePath != seeds[j].FilePath {
					return seeds[i].FilePath < seeds[j].FilePath
				}
				return seeds[i].StartLine < seeds[j].StartLine
			})
			if len(seeds) > MaxBlastSymbols {
				seeds = seeds[:MaxBlastSymbols]
			}
			q.Seeds = seeds
		}

		if len(blast.Impacted) > 0 {
			syms := make([]BlastImpactedSymbolItem, 0, len(blast.Impacted))
			for _, im := range blast.Impacted {
				fp := redactSecretPath(im.FilePath)
				qn := im.QualifiedName
				if policy.SecretPathSpelling(im.FilePath) {
					qn = WithheldSecretSymbol
				}
				syms = append(syms, BlastImpactedSymbolItem{
					QualifiedName: qn,
					FilePath:      fp,
					Distance:      im.Distance,
				})
			}
			sort.Slice(syms, func(i, j int) bool {
				if syms[i].Distance != syms[j].Distance {
					return syms[i].Distance < syms[j].Distance
				}
				if syms[i].QualifiedName != syms[j].QualifiedName {
					return syms[i].QualifiedName < syms[j].QualifiedName
				}
				return syms[i].FilePath < syms[j].FilePath
			})
			if len(syms) > MaxBlastSymbols {
				syms = syms[:MaxBlastSymbols]
			}
			q.ImpactedSymbols = syms
		}
	}

	completenessGap := false
	addCompletenessGap := func(code, path, msg string) {
		completenessGap = true
		if opts.AllowIncompleteBlast {
			q.Notices = append(q.Notices, NoticeItem{
				Code:    code,
				Path:    path,
				Message: msg,
			})
			return
		}
		q.Degraded = append(q.Degraded, DegradedItem{
			Code:    code,
			Path:    path,
			Message: msg,
		})
	}

	for _, u := range blast.Unavailable {
		switch u.Kind {
		case "impact_incomplete":
			msg := "Impact walk stopped at depth limit; impact counts are a lower bound."
			if u.Depth != nil && u.Reached != nil {
				msg = fmt.Sprintf("Impact walk stopped at depth %d (%d symbols reached); impact counts are a lower bound.", *u.Depth, *u.Reached)
			}
			addCompletenessGap(BlastNoticeImpactIncomplete, "", msg)
		case "affected_tests_incomplete":
			addCompletenessGap(BlastNoticeTestsIncomplete, "", "Affected-test walk stopped at limit; test list is a lower bound.")
		case "owners_unavailable":
			q.Notices = append(q.Notices, NoticeItem{
				Code:    BlastNoticeOwnersUnavailable,
				Message: "Code ownership data unavailable; not required for PR gate.",
			})
		case "change_unattributed":
			// Resolved per-entry via blast.Unattributed below.
		case "partial_coverage":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegPartialCoverage,
				Message: "DevMap blast analyzed a prioritized subset of changed files; impact is a lower bound.",
			})
		default:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegUnknownUnavailable,
				Message: "DevMap blast reported an unrecognized completeness limitation.",
			})
		}
	}

	for _, u := range blast.Unattributed {
		redactedPath := redactSecretPath(u.Path)
		switch u.Reason {
		case "outside_every_symbol":
			addCompletenessGap(BlastNoticeOutsideEverySymbol, redactedPath, "Changed lines lie outside any indexed symbol; impact is a lower bound.")
		case "no_post_image_lines":
			if u.Status == "deleted" {
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegFileDeleted,
					Path:    redactedPath,
					Message: "Deleted file has no post-image lines; pre-image importers cannot be fully verified.",
				})
			} else if u.Status == "binary" {
				// Binary files carry no symbols; a missing post-image is expected
				// and is not a blast completeness gap.
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeNoPostImageLines,
					Path:    redactedPath,
					Message: "Changed hunk has no post-image lines to map to a symbol.",
				})
			} else {
				addCompletenessGap(BlastNoticeNoPostImageLines, redactedPath, "Changed hunk has no post-image lines to map to a symbol.")
			}
		case "file_renamed":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegFileRenamed,
				Path:    redactedPath,
				Message: "File was renamed without content edits; pre-image importers cannot be verified.",
			})
		case "file_not_indexed":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegFileNotIndexed,
				Path:    redactedPath,
				Message: "Changed file is not indexed by DevMap.",
			})
		case "basis_mismatch":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegBasisMismatch,
				Path:    redactedPath,
				Message: "DevMap index basis does not match file revision.",
			})
		case "content_unavailable":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegContentUnavailable,
				Path:    redactedPath,
				Message: "DevMap could not read file content for blast analysis.",
			})
		case "beyond_end_of_file":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegBeyondEndOfFile,
				Path:    redactedPath,
				Message: "Changed range falls beyond indexed file length.",
			})
		default:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegUnknownUnattrib,
				Path:    redactedPath,
				Message: "Changed range has an unrecognized DevMap unattributed reason.",
			})
		}
	}

	// An answer cut to fit devmap's byte budget holds a prefix of each cut
	// list, so every count and list above is a lower bound. It is Degraded,
	// never a notice and never waived, and the blast is never complete.
	if tr := blast.Truncation; tr != nil {
		q.Complete = false
		q.Degraded = append(q.Degraded, DegradedItem{
			Code:    BlastDegResultTruncated,
			Message: blastTruncationMessage(tr),
		})
	}

	// The producer marks the blast incomplete for causes this qualifier treats
	// as notice-only (owners_unavailable, binary no_post_image_lines). When
	// every stated cause is notice-only, the blast is complete for the gate.
	// Unexplained incompleteness (no stated cause), any completeness gap
	// (waived or not) and any degraded item keep it incomplete.
	if !q.Complete && len(blast.Unavailable) > 0 && !completenessGap && len(q.Degraded) == 0 {
		q.Complete = true
	}

	q.Degraded = sortDegradedItems(q.Degraded)
	q.Notices = sortNoticeItems(q.Notices)
	return q
}

// blastTruncationLists are the lists a truncation message names by name. The
// pointer comes from the producer; only these fixed words reach the report.
var blastTruncationLists = []string{"changed_files", "seeds", "impacted", "tests", "files", "modules", "unattributed", "unavailable", "owners"}

// blastTruncationMessage describes a byte-budget cut in fixed vocabulary and
// numbers only.
func blastTruncationMessage(tr *devmap.BlastTruncation) string {
	var cut []string
	named := 0
	for _, list := range blastTruncationLists {
		for _, a := range tr.Arrays {
			if a.Pointer == "/"+list {
				named++
				cut = append(cut, fmt.Sprintf("%s kept %d of %d", list, a.Kept, a.Total))
				break
			}
		}
	}
	if len(tr.Arrays) == 0 {
		cut = append(cut, "the lists cut were not named")
	} else if other := max(tr.ArraysTotal, len(tr.Arrays)) - named; other > 0 {
		cut = append(cut, fmt.Sprintf("%d other list(s) cut", other))
	}
	return fmt.Sprintf("DevMap cut its blast answer to fit a %d-byte budget (%d bytes uncut): %s; changed files, impact and affected tests are a lower bound.",
		tr.BudgetBytes, tr.OriginalBytes, strings.Join(cut, ", "))
}

func summarizeBlastSubsystems(blast *devmap.Blast, m *repomap.Map) ([]SubsystemBlast, []string) {
	bySub := map[string]*SubsystemBlast{}
	layers := map[string]struct{}{}

	resolve := func(p string) (subsystem, layer string) {
		if p == "" {
			return "", ""
		}
		if policy.SecretPathSpelling(p) {
			return policy.WithheldSecretPath, "secret"
		}
		if m != nil {
			if area, l, ok := m.SubsystemForPath(p); ok && area != "" {
				return area, l
			}
		}
		dir := path.Dir(strings.TrimPrefix(strings.ReplaceAll(p, "\\", "/"), "./"))
		if dir == "" || dir == "." {
			dir = "."
		}
		return dir, repomap.InferLayer(dir)
	}

	entry := func(p string) *SubsystemBlast {
		sub, layer := resolve(p)
		if sub == "" {
			return nil
		}
		e, ok := bySub[sub]
		if !ok {
			e = &SubsystemBlast{Subsystem: sub, Layer: layer}
			bySub[sub] = e
		}
		if layer != "" {
			layers[layer] = struct{}{}
		}
		return e
	}

	for _, f := range blast.ChangedFiles {
		if e := entry(f.Path); e != nil {
			e.ChangedFiles++
		}
	}
	for _, s := range blast.Seeds {
		if e := entry(s.FilePath); e != nil {
			e.Seeds++
		}
	}
	for _, imp := range blast.Impacted {
		if e := entry(imp.FilePath); e != nil {
			e.Impacted++
		}
	}

	subsystems := make([]SubsystemBlast, 0, len(bySub))
	for _, e := range bySub {
		subsystems = append(subsystems, *e)
	}
	sort.Slice(subsystems, func(i, j int) bool {
		return subsystems[i].Subsystem < subsystems[j].Subsystem
	})

	layerList := make([]string, 0, len(layers))
	for l := range layers {
		layerList = append(layerList, l)
	}
	sort.Strings(layerList)
	return subsystems, layerList
}
