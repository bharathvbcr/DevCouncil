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

	BlastDegFileNotIndexed        = "blast_file_not_indexed"
	BlastDegFileRenamed           = "blast_file_renamed"
	BlastDegFileDeleted           = "blast_file_deleted"
	BlastDegBasisMismatch         = "blast_basis_mismatch"
	BlastDegContentUnavailable    = "blast_content_unavailable"
	BlastDegBeyondEndOfFile       = "blast_beyond_end_of_file"
	BlastDegPartialCoverage       = "blast_partial_coverage"
	BlastDegUnknownUnavailable    = "blast_unknown_unavailable"
	BlastDegUnknownUnattrib       = "blast_unknown_unattributed"
	BlastDegImpactIncomplete      = "blast_impact_incomplete"
	BlastDegTestsIncomplete       = "blast_affected_tests_incomplete"
	BlastDegNoPostImageLines      = "blast_no_post_image_lines"
	BlastDegOutsideEverySymbol    = "blast_outside_every_symbol"
	BlastDegIncompleteUnexplained = "blast_incomplete_unexplained"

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

// BlastPolicy controls the tiered blast completeness policy, disclosure tier,
// and trusted full-suite fallback proof for QualifyBlastWithPolicy.
type BlastPolicy struct {
	// Detail controls the egress disclosure tier (`paths` default, `symbols` opt-in).
	Detail string
	// StrictUnattributed promotes `outside_every_symbol` from an advisory notice
	// to a hard Degraded item.
	StrictUnattributed bool
	// FullSuiteVerifiedSHA is the trusted 40-hex commit SHA verified by a CI
	// full test suite fallback run. It must equal headSHA for fallback
	// resolution to apply.
	FullSuiteVerifiedSHA string
}

// CompletenessTier returns the canonical fixed-vocabulary tier name for p.
func (p BlastPolicy) CompletenessTier() string {
	if p.StrictUnattributed {
		return BlastCompletenessTierStrict
	}
	return BlastCompletenessTierDefault
}

// QualifyBlast validates a DevMap blast result against headSHA using the
// default tiered blast completeness policy (no full-suite fallback proof),
// egress-safe `paths` disclosure tier, and directory-derived subsystem summaries.
func QualifyBlast(blast *devmap.Blast, blastErr error, headSHA string) BlastQualification {
	return QualifyBlastWithPolicyAndMap(blast, blastErr, headSHA, BlastPolicy{}, nil)
}

// QualifyBlastWithDetail validates a DevMap blast result against headSHA using
// the requested disclosure tier (`paths` default or `symbols` opt-in).
func QualifyBlastWithDetail(blast *devmap.Blast, blastErr error, headSHA string, detail string) BlastQualification {
	return QualifyBlastWithPolicyAndMap(blast, blastErr, headSHA, BlastPolicy{Detail: detail}, nil)
}

// QualifyBlastWithMap is QualifyBlast with an authoritative DevMap repo map
// for subsystem and layer ownership (nil falls back to directory/layer
// inference).
func QualifyBlastWithMap(blast *devmap.Blast, blastErr error, headSHA string, m *repomap.Map) BlastQualification {
	return QualifyBlastWithPolicyAndMap(blast, blastErr, headSHA, BlastPolicy{}, m)
}

// QualifyBlastWithPolicy is QualifyBlastWithPolicyAndMap without a repo map.
func QualifyBlastWithPolicy(blast *devmap.Blast, blastErr error, headSHA string, bp BlastPolicy) BlastQualification {
	return QualifyBlastWithPolicyAndMap(blast, blastErr, headSHA, bp, nil)
}

// QualifyBlastWithPolicyAndMap validates a DevMap blast result against headSHA, maps
// ChangedFiles, Seeds, and Impacted symbols to DevMap subsystems and layers
// (using m when available), and classifies every completeness signal according to the tiered fail-closed
// PR Gate contract:
//
//   - Decode/invocation failure, Head() != headSHA, invalid repository paths,
//     or change_unattributed/unattributed list disagreement -> Error.
//   - impact_incomplete, affected_tests_incomplete, and no_post_image_lines
//     with no binary or deleted status -> hard Degraded by default; converted
//     to audited Notices when trusted full-suite fallback proof matches headSHA.
//   - binary no_post_image_lines -> advisory Notice.
//   - outside_every_symbol -> advisory Notice by default, or Degraded when
//     bp.StrictUnattributed is enabled.
//   - owners_unavailable -> advisory Notice.
//   - file_not_indexed, file_renamed, deleted no_post_image_lines,
//     basis_mismatch, content_unavailable, beyond_end_of_file, unexplained
//     blast.Complete==false, or any unknown unavailable/unattributed kind ->
//     non-waivable Degraded.
//   - Secret-spelling paths are withheld via redactSecretPath.
//   - Owner names and emails are never copied to egress structs (at most OwnerCount).
//   - Seed and impacted symbol slices are populated ONLY when bp.Detail == "symbols".
func QualifyBlastWithPolicyAndMap(blast *devmap.Blast, blastErr error, headSHA string, bp BlastPolicy, m *repomap.Map) BlastQualification {
	normDetail, detailErr := NormalizeBlastDetail(bp.Detail)
	if detailErr != nil {
		normDetail = BlastDetailPaths
	}

	fullSuiteValid := bp.FullSuiteVerifiedSHA != "" &&
		gitrev.IsSHA40(bp.FullSuiteVerifiedSHA) &&
		gitrev.IsSHA40(headSHA) &&
		bp.FullSuiteVerifiedSHA == headSHA

	fallbackState := FullSuiteFallbackNone
	if fullSuiteValid {
		fallbackState = FullSuiteFallbackVerified
	}

	q := BlastQualification{
		CompletenessTier:  bp.CompletenessTier(),
		FullSuiteVerified: fullSuiteValid,
		FullSuiteFallback: fallbackState,
		Detail:            normDetail,
		AffectedTests:     []string{},
		Degraded:          []DegradedItem{},
		Notices:           []NoticeItem{},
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

	// Deduplicate affected tests by redacted path, keeping the shortest distance.
	testDist := make(map[string]int, len(blast.Tests))
	for _, t := range blast.Tests {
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

	for _, u := range blast.Unavailable {
		switch u.Kind {
		case "impact_incomplete":
			if fullSuiteValid {
				msg := "Impact walk stopped at depth limit; resolved by full-suite fallback verification."
				if u.Depth != nil && u.Reached != nil {
					msg = fmt.Sprintf("Impact walk stopped at depth %d (%d symbols reached); resolved by full-suite fallback verification.", *u.Depth, *u.Reached)
				}
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeImpactIncomplete,
					Message: msg,
				})
				q.FallbackResolved++
			} else {
				msg := "Impact walk stopped at depth limit; full-suite verification is required."
				if u.Depth != nil && u.Reached != nil {
					msg = fmt.Sprintf("Impact walk stopped at depth %d (%d symbols reached); full-suite verification is required.", *u.Depth, *u.Reached)
				}
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegImpactIncomplete,
					Message: msg,
				})
			}
		case "affected_tests_incomplete":
			if fullSuiteValid {
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeTestsIncomplete,
					Message: "Affected-test walk stopped at limit; resolved by full-suite fallback verification.",
				})
				q.FallbackResolved++
			} else {
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegTestsIncomplete,
					Message: "Affected-test walk stopped at limit; full-suite verification is required.",
				})
			}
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
			if bp.StrictUnattributed {
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegOutsideEverySymbol,
					Path:    redactedPath,
					Message: "Changed lines lie outside any indexed symbol; strict unattributed policy requires symbol attribution.",
				})
			} else {
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeOutsideEverySymbol,
					Path:    redactedPath,
					Message: "Changed lines lie outside any indexed symbol; impact is a lower bound.",
				})
			}
		case "no_post_image_lines":
			switch {
			case u.Status == "deleted":
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegFileDeleted,
					Path:    redactedPath,
					Message: "Deleted file has no post-image lines; pre-image importers cannot be fully verified.",
				})
			case u.Status == "binary":
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeNoPostImageLines,
					Path:    redactedPath,
					Message: "Changed binary file has no post-image lines to map to a symbol.",
				})
			case fullSuiteValid:
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeNoPostImageLines,
					Path:    redactedPath,
					Message: "Changed hunk has no post-image lines to map to a symbol; resolved by full-suite fallback verification.",
				})
				q.FallbackResolved++
			default:
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegNoPostImageLines,
					Path:    redactedPath,
					Message: "Changed hunk has no post-image lines to map to a symbol; full-suite verification is required.",
				})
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

	// Fail closed if DevMap reported Complete=false without any explained cause.
	if !blast.Complete && len(blast.Unavailable) == 0 && len(blast.Unattributed) == 0 {
		q.Degraded = append(q.Degraded, DegradedItem{
			Code:    BlastDegIncompleteUnexplained,
			Message: "DevMap blast reported incomplete without an explained cause.",
		})
	}

	if q.FallbackResolved > 0 {
		q.FullSuiteFallback = FullSuiteFallbackApplied
	}

	q.Degraded = sortDegradedItems(q.Degraded)
	q.Notices = sortNoticeItems(q.Notices)
	return q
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
