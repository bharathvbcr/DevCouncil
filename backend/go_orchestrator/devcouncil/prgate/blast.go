package prgate

import (
	"cmp"
	"fmt"
	"path"
	"slices"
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
	// BlastDegResultTruncated: devmap cut lists out of its answer to fit a JSON
	// byte budget. Full-suite fallback proof does not resolve it: that covers a
	// walk that stopped early, not an answer the gate did not receive.
	BlastDegResultTruncated = "blast_result_truncated"

	BlastNoticeImpactIncomplete   = "blast_impact_incomplete"
	BlastNoticeTestsIncomplete    = "blast_affected_tests_incomplete"
	BlastNoticeOwnersUnavailable  = "blast_owners_unavailable"
	BlastNoticeOutsideEverySymbol = "blast_outside_every_symbol"
	BlastNoticeNoPostImageLines   = "blast_no_post_image_lines"
)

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
// default tiered blast completeness policy (no full-suite fallback proof) and
// directory-derived subsystem summaries.
func QualifyBlast(blast *devmap.Blast, blastErr error, headSHA string) BlastQualification {
	return QualifyBlastWithPolicyAndMap(blast, blastErr, headSHA, BlastPolicy{}, nil)
}

// QualifyBlastWithMap is QualifyBlast with an authoritative DevMap repo map
// for subsystem and layer ownership (nil falls back to directory/layer
// inference).
func QualifyBlastWithMap(blast *devmap.Blast, blastErr error, headSHA string, m *repomap.Map) BlastQualification {
	return QualifyBlastWithPolicyAndMap(blast, blastErr, headSHA, BlastPolicy{}, m)
}

// QualifyBlastWithPolicy is QualifyBlastWithPolicyAndMap without a repo map.
func QualifyBlastWithPolicy(blast *devmap.Blast, blastErr error, headSHA string, policy BlastPolicy) BlastQualification {
	return QualifyBlastWithPolicyAndMap(blast, blastErr, headSHA, policy, nil)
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
//     policy.StrictUnattributed is enabled.
//   - owners_unavailable -> advisory Notice.
//   - file_not_indexed, file_renamed, deleted no_post_image_lines,
//     basis_mismatch, content_unavailable, beyond_end_of_file, unexplained
//     blast.Complete==false, an answer cut to fit a byte budget, or any unknown
//     unavailable/unattributed kind -> non-waivable Degraded.
func QualifyBlastWithPolicyAndMap(blast *devmap.Blast, blastErr error, headSHA string, policy BlastPolicy, m *repomap.Map) BlastQualification {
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
	for _, f := range blast.Files {
		if err := gitrev.CheckRepoPath(f.Path); err != nil {
			q.Error = true
			q.ErrorCode = BlastErrInvalidPath
			return q
		}
	}
	for _, mod := range blast.Modules {
		if mod.Path == "." {
			continue
		}
		if err := gitrev.CheckRepoPath(mod.Path); err != nil {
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

	// Classify blast completeness signals using the shared fail-closed policy.
	cls := blast.ClassifyCompleteness()
	env := devmap.CompletenessEnvelopeFromBlastClassification(blast.Complete, cls)
	q.CompletenessEnvelope = &env
	if cls.UnattributedMismatch {
		q.Error = true
		q.ErrorCode = BlastErrUnattributedMismatch
		return q
	}

	q.Available = true
	q.Complete = blast.Complete && blast.Truncation == nil
	q.ChangedFilesCount = len(blast.ChangedFiles)
	q.SeedsCount = len(blast.Seeds)
	q.ImpactedCount = len(blast.Impacted)
	q.UnattributedCount = len(blast.Unattributed)

	q.AffectedSubsystems, q.AffectedLayers = summarizeBlastSubsystems(blast, m)

	addBlastDetails(&q, blast)

	for _, sig := range cls.Signals {
		switch sig.Kind {
		case devmap.BlastSignalKindImpactIncomplete:
			if fullSuiteValid {
				msg := "Impact walk stopped at depth limit; resolved by full-suite fallback verification."
				if sig.Depth != nil && sig.Reached != nil {
					msg = fmt.Sprintf("Impact walk stopped at depth %d (%d symbols reached); resolved by full-suite fallback verification.", *sig.Depth, *sig.Reached)
				}
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeImpactIncomplete,
					Message: msg,
				})
				q.FallbackResolved++
			} else {
				msg := "Impact walk stopped at depth limit; full-suite verification is required."
				if sig.Depth != nil && sig.Reached != nil {
					msg = fmt.Sprintf("Impact walk stopped at depth %d (%d symbols reached); full-suite verification is required.", *sig.Depth, *sig.Reached)
				}
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegImpactIncomplete,
					Message: msg,
				})
			}
		case devmap.BlastSignalKindTestsIncomplete:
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
		case devmap.BlastSignalKindOwnersUnavailable:
			q.Notices = append(q.Notices, NoticeItem{
				Code:    BlastNoticeOwnersUnavailable,
				Message: "Code ownership data unavailable; not required for PR gate.",
			})
		case devmap.BlastSignalKindPartialCoverage:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegPartialCoverage,
				Message: "DevMap blast analyzed a prioritized subset of changed files; impact is a lower bound.",
			})
		case devmap.BlastSignalKindUnknownUnavailable:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegUnknownUnavailable,
				Message: "DevMap blast reported an unrecognized completeness limitation.",
			})
		case devmap.BlastSignalKindOutsideEverySymbol:
			if policy.StrictUnattributed {
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegOutsideEverySymbol,
					Path:    sig.Path,
					Message: "Changed lines lie outside any indexed symbol; strict unattributed policy requires symbol attribution.",
				})
			} else {
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeOutsideEverySymbol,
					Path:    sig.Path,
					Message: "Changed lines lie outside any indexed symbol; impact is a lower bound.",
				})
			}
		case devmap.BlastSignalKindFileDeleted:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegFileDeleted,
				Path:    sig.Path,
				Message: "Deleted file has no post-image lines; pre-image importers cannot be fully verified.",
			})
		case devmap.BlastSignalKindNoPostImageBinary:
			q.Notices = append(q.Notices, NoticeItem{
				Code:    BlastNoticeNoPostImageLines,
				Path:    sig.Path,
				Message: "Changed binary file has no post-image lines to map to a symbol.",
			})
		case devmap.BlastSignalKindNoPostImageLines:
			if fullSuiteValid {
				q.Notices = append(q.Notices, NoticeItem{
					Code:    BlastNoticeNoPostImageLines,
					Path:    sig.Path,
					Message: "Changed hunk has no post-image lines to map to a symbol; resolved by full-suite fallback verification.",
				})
				q.FallbackResolved++
			} else {
				q.Degraded = append(q.Degraded, DegradedItem{
					Code:    BlastDegNoPostImageLines,
					Path:    sig.Path,
					Message: "Changed hunk has no post-image lines to map to a symbol; full-suite verification is required.",
				})
			}
		case devmap.BlastSignalKindFileRenamed:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegFileRenamed,
				Path:    sig.Path,
				Message: "File was renamed without content edits; pre-image importers cannot be verified.",
			})
		case devmap.BlastSignalKindFileNotIndexed:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegFileNotIndexed,
				Path:    sig.Path,
				Message: "Changed file is not indexed by DevMap.",
			})
		case devmap.BlastSignalKindBasisMismatch:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegBasisMismatch,
				Path:    sig.Path,
				Message: "DevMap index basis does not match file revision.",
			})
		case devmap.BlastSignalKindContentUnavailable:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegContentUnavailable,
				Path:    sig.Path,
				Message: "DevMap could not read file content for blast analysis.",
			})
		case devmap.BlastSignalKindBeyondEndOfFile:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegBeyondEndOfFile,
				Path:    sig.Path,
				Message: "Changed range falls beyond indexed file length.",
			})
		case devmap.BlastSignalKindResultTruncated:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegResultTruncated,
				Message: blastTruncationMessage(blast.Truncation),
			})
		case devmap.BlastSignalKindIncompleteUnexplained:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegIncompleteUnexplained,
				Message: "DevMap blast reported incomplete without an explained cause.",
			})
		default:
			q.Degraded = append(q.Degraded, DegradedItem{
				Code:    BlastDegUnknownUnattrib,
				Path:    sig.Path,
				Message: "Changed range has an unrecognized DevMap unattributed reason.",
			})
		}
	}

	if q.FallbackResolved > 0 {
		q.FullSuiteFallback = FullSuiteFallbackApplied
	}

	q.Degraded = sortDegradedItems(q.Degraded)
	q.Notices = sortNoticeItems(q.Notices)
	return q
}

// addBlastDetails fills the path-only lists behind the blast counts: affected
// test files, impacted modules and impacted files. Secret-spelled paths are
// withheld before sorting, so neither a name nor its place in the order gets
// out, and each withheld entry still counts once.
func addBlastDetails(q *BlastQualification, blast *devmap.Blast) {
	nearest := make(map[string]int, len(blast.Tests))
	for _, t := range blast.Tests {
		if d, seen := nearest[t.Path]; !seen || t.Distance < d {
			nearest[t.Path] = t.Distance
		}
	}
	for p, d := range nearest {
		p = redactSecretPath(p)
		q.AffectedTests = append(q.AffectedTests, p)
		q.AffectedTestDetails = append(q.AffectedTestDetails, BlastTestItem{Path: p, Distance: d})
	}
	sort.Strings(q.AffectedTests)
	slices.SortFunc(q.AffectedTestDetails, func(a, b BlastTestItem) int {
		return cmp.Or(cmp.Compare(a.Distance, b.Distance), cmp.Compare(a.Path, b.Path))
	})
	q.AffectedTestDetails = capBlastDetails(q.AffectedTestDetails)

	q.ImpactedModulesCount = len(blast.Modules)
	for _, mod := range blast.Modules {
		if q.ModuleTestSignals == nil {
			q.ModuleTestSignals = map[string]int{}
		}
		q.ModuleTestSignals[mod.TestSignal]++
		q.ImpactedModules = append(q.ImpactedModules, BlastModuleItem{
			Path:            redactSecretDir(mod.Path),
			Files:           mod.Files,
			Symbols:         mod.Symbols,
			NearestDistance: mod.NearestDistance,
			Changed:         mod.Changed,
			TestSignal:      mod.TestSignal,
		})
	}
	// Withheld entries can share a path, so the counts settle their order.
	slices.SortStableFunc(q.ImpactedModules, func(a, b BlastModuleItem) int {
		return cmp.Or(cmp.Compare(a.NearestDistance, b.NearestDistance), cmp.Compare(a.Path, b.Path),
			cmp.Compare(b.Symbols, a.Symbols), cmp.Compare(b.Files, a.Files))
	})
	q.ImpactedModules = capBlastDetails(q.ImpactedModules)

	q.ImpactedFilesCount = len(blast.Files)
	for _, f := range blast.Files {
		q.ImpactedFiles = append(q.ImpactedFiles, BlastFileItem{
			Path:            redactSecretPath(f.Path),
			Symbols:         f.Symbols,
			NearestDistance: f.NearestDistance,
			Changed:         f.Changed,
		})
	}
	slices.SortStableFunc(q.ImpactedFiles, func(a, b BlastFileItem) int {
		return cmp.Or(cmp.Compare(a.NearestDistance, b.NearestDistance), cmp.Compare(a.Path, b.Path),
			cmp.Compare(b.Symbols, a.Symbols))
	})
	q.ImpactedFiles = capBlastDetails(q.ImpactedFiles)
}

func capBlastDetails[T any](items []T) []T {
	if len(items) > MaxBlastDetailItems {
		return slices.Clone(items[:MaxBlastDetailItems])
	}
	return items
}

// redactSecretDir withholds a directory that is itself secret-spelled or whose
// every child would be: a `secrets/**` rule matches the files, not the
// directory name on its own.
func redactSecretDir(dir string) string {
	if dir != "." && (policy.SecretPathSpelling(dir) || policy.SecretPathSpelling(dir+"/x")) {
		return policy.WithheldSecretPath
	}
	return dir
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
	budget := "a byte budget"
	if tr.BudgetBytes > 0 {
		budget = fmt.Sprintf("a %d-byte budget (%d bytes uncut)", tr.BudgetBytes, tr.OriginalBytes)
	}
	return fmt.Sprintf("DevMap cut its blast answer to fit %s: %s; changed files, impact and affected tests are a lower bound.",
		budget, strings.Join(cut, ", "))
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
