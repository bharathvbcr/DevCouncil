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
)

// NormalizeBlastDetail validates and normalizes --blast-detail ("paths" or "symbols").
func NormalizeBlastDetail(raw string) (string, error) {
	switch raw {
	case "", BlastDetailPaths:
		return BlastDetailPaths, nil
	case BlastDetailSymbols:
		return BlastDetailSymbols, nil
	default:
		return "", fmt.Errorf("invalid --blast-detail %q (expected paths or symbols)", raw)
	}
}

// BlastPolicy controls the tiered blast completeness policy and trusted
// full-suite fallback proof for QualifyBlastWithPolicy.
type BlastPolicy struct {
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
// default `paths` privacy mode, and directory-derived subsystem summaries.
func QualifyBlast(blast *devmap.Blast, blastErr error, headSHA string) BlastQualification {
	return QualifyBlastWithPolicyMapAndDetail(blast, blastErr, headSHA, BlastPolicy{}, nil, BlastDetailPaths)
}

// QualifyBlastWithDetail validates a DevMap blast result against headSHA with
// the requested blast detail level ("paths" or "symbols").
func QualifyBlastWithDetail(blast *devmap.Blast, blastErr error, headSHA, detail string) BlastQualification {
	return QualifyBlastWithPolicyMapAndDetail(blast, blastErr, headSHA, BlastPolicy{}, nil, detail)
}

// QualifyBlastWithMap is QualifyBlast with an authoritative DevMap repo map
// for subsystem and layer ownership (nil falls back to directory/layer
// inference).
func QualifyBlastWithMap(blast *devmap.Blast, blastErr error, headSHA string, m *repomap.Map) BlastQualification {
	return QualifyBlastWithPolicyMapAndDetail(blast, blastErr, headSHA, BlastPolicy{}, m, BlastDetailPaths)
}

// QualifyBlastWithPolicy is QualifyBlastWithPolicyAndMap without a repo map.
func QualifyBlastWithPolicy(blast *devmap.Blast, blastErr error, headSHA string, policy BlastPolicy) BlastQualification {
	return QualifyBlastWithPolicyMapAndDetail(blast, blastErr, headSHA, policy, nil, BlastDetailPaths)
}

// QualifyBlastWithPolicyAndMap validates a DevMap blast result against headSHA
// in default `paths` privacy mode.
func QualifyBlastWithPolicyAndMap(blast *devmap.Blast, blastErr error, headSHA string, policy BlastPolicy, m *repomap.Map) BlastQualification {
	return QualifyBlastWithPolicyMapAndDetail(blast, blastErr, headSHA, policy, m, BlastDetailPaths)
}

// QualifyBlastWithPolicyMapAndDetail validates a DevMap blast result against
// headSHA, maps ChangedFiles, Seeds, and Impacted symbols to DevMap subsystems
// and layers (using m when available), preserves privacy-safe blast rollups
// (withholding Owner.Email and gating Seeds on detail == BlastDetailSymbols),
// and classifies every completeness signal according to the tiered fail-closed
// PR Gate contract.
func QualifyBlastWithPolicyMapAndDetail(blast *devmap.Blast, blastErr error, headSHA string, policy BlastPolicy, m *repomap.Map, detail string) BlastQualification {
	if detail != BlastDetailSymbols {
		detail = BlastDetailPaths
	}
	fullSuiteValid := policy.FullSuiteVerifiedSHA != "" &&
		gitrev.IsSHA40(policy.FullSuiteVerifiedSHA) &&
		gitrev.IsSHA40(headSHA) &&
		policy.FullSuiteVerifiedSHA == headSHA

	fallbackState := FullSuiteFallbackNone
	if fullSuiteValid {
		fallbackState = FullSuiteFallbackVerified
	}
	q := BlastQualification{
		CompletenessTier:  policy.CompletenessTier(),
		FullSuiteVerified: fullSuiteValid,
		FullSuiteFallback: fallbackState,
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
	for _, imp := range blast.Impacted {
		if err := gitrev.CheckRepoPath(imp.FilePath); err != nil {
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
		if m.Path != "." {
			if err := gitrev.CheckRepoPath(m.Path); err != nil {
				q.Error = true
				q.ErrorCode = BlastErrInvalidPath
				return q
			}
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
	q.UnattributedCount = len(blast.Unattributed)

	for _, s := range blast.Seeds {
		if s.ChangedLines > 0 {
			q.ChangedLinesTotal += s.ChangedLines
		}
		if s.DeletionOnly {
			q.DeletionOnlySeeds++
		}
		if detail == BlastDetailSymbols {
			safePath := redactSecretPath(s.FilePath)
			qName := s.QualifiedName
			if safePath != s.FilePath {
				// Never leak symbol names from secret-spelling paths.
				qName = safePath
			}
			q.Seeds = append(q.Seeds, BlastSeedItem{
				FilePath:      safePath,
				QualifiedName: qName,
				StartLine:     s.StartLine,
				EndLine:       s.EndLine,
				ChangedLines:  s.ChangedLines,
				DeletionOnly:  s.DeletionOnly,
			})
		}
	}
	if len(q.Seeds) > 0 {
		sort.Slice(q.Seeds, func(i, j int) bool {
			if q.Seeds[i].ChangedLines != q.Seeds[j].ChangedLines {
				return q.Seeds[i].ChangedLines > q.Seeds[j].ChangedLines
			}
			if q.Seeds[i].FilePath != q.Seeds[j].FilePath {
				return q.Seeds[i].FilePath < q.Seeds[j].FilePath
			}
			return q.Seeds[i].QualifiedName < q.Seeds[j].QualifiedName
		})
	}

	if len(blast.Files) > 0 {
		q.Files = make([]BlastFileItem, 0, len(blast.Files))
		for _, f := range blast.Files {
			q.Files = append(q.Files, BlastFileItem{
				Path:            redactSecretPath(f.Path),
				Symbols:         f.Symbols,
				NearestDistance: f.NearestDistance,
				Changed:         f.Changed,
			})
		}
		sort.Slice(q.Files, func(i, j int) bool {
			if q.Files[i].NearestDistance != q.Files[j].NearestDistance {
				return q.Files[i].NearestDistance < q.Files[j].NearestDistance
			}
			return q.Files[i].Path < q.Files[j].Path
		})
	}

	if len(blast.Modules) > 0 {
		q.Modules = make([]BlastModuleItem, 0, len(blast.Modules))
		for _, m := range blast.Modules {
			modPath := m.Path
			if modPath != "." {
				modPath = redactSecretPath(modPath)
			}
			q.Modules = append(q.Modules, BlastModuleItem{
				Path:            modPath,
				Files:           m.Files,
				Symbols:         m.Symbols,
				NearestDistance: m.NearestDistance,
				Changed:         m.Changed,
				TestSignal:      safeWord(m.TestSignal),
			})
		}
		sort.Slice(q.Modules, func(i, j int) bool {
			if q.Modules[i].NearestDistance != q.Modules[j].NearestDistance {
				return q.Modules[i].NearestDistance < q.Modules[j].NearestDistance
			}
			return q.Modules[i].Path < q.Modules[j].Path
		})
	}

	q.AffectedSubsystems, q.AffectedLayers = summarizeBlastSubsystems(blast, m)

	seenTests := make(map[string]struct{}, len(blast.Tests))
	for _, t := range blast.Tests {
		safePath := redactSecretPath(t.Path)
		if _, dup := seenTests[safePath]; !dup {
			seenTests[safePath] = struct{}{}
			q.AffectedTests = append(q.AffectedTests, safePath)
		}
	}
	sort.Strings(q.AffectedTests)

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
		switch u.Reason {
		case "outside_every_symbol":
			if policy.StrictUnattributed {
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegOutsideEverySymbol,
					Path:    u.Path,
					Message: "Changed lines lie outside any indexed symbol; strict unattributed policy requires symbol attribution.",
				})
			} else {
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeOutsideEverySymbol,
					Path:    u.Path,
					Message: "Changed lines lie outside any indexed symbol; impact is a lower bound.",
				})
			}
		case "no_post_image_lines":
			switch {
			case u.Status == "deleted":
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegFileDeleted,
					Path:    u.Path,
					Message: "Deleted file has no post-image lines; pre-image importers cannot be fully verified.",
				})
			case u.Status == "binary":
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeNoPostImageLines,
					Path:    u.Path,
					Message: "Changed binary file has no post-image lines to map to a symbol.",
				})
			case fullSuiteValid:
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeNoPostImageLines,
					Path:    u.Path,
					Message: "Changed hunk has no post-image lines to map to a symbol; resolved by full-suite fallback verification.",
				})
				q.FallbackResolved++
			default:
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegNoPostImageLines,
					Path:    u.Path,
					Message: "Changed hunk has no post-image lines to map to a symbol; full-suite verification is required.",
				})
			}
		case "file_renamed":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegFileRenamed,
				Path:    u.Path,
				Message: "File was renamed without content edits; pre-image importers cannot be verified.",
			})
		case "file_not_indexed":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegFileNotIndexed,
				Path:    u.Path,
				Message: "Changed file is not indexed by DevMap.",
			})
		case "basis_mismatch":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegBasisMismatch,
				Path:    u.Path,
				Message: "DevMap index basis does not match file revision.",
			})
		case "content_unavailable":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegContentUnavailable,
				Path:    u.Path,
				Message: "DevMap could not read file content for blast analysis.",
			})
		case "beyond_end_of_file":
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegBeyondEndOfFile,
				Path:    u.Path,
				Message: "Changed range falls beyond indexed file length.",
			})
		default:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegUnknownUnattrib,
				Path:    u.Path,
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
