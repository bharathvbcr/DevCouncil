package devmap

import "encoding/json"

// BlastSignalClass is the canonical fail-closed classification of a single
// DevMap blast completeness signal (from Unavailable, Unattributed, or an
// unexplained Complete == false).
type BlastSignalClass int

const (
	// BlastSignalOwnersUnavailable is an advisory signal: code ownership data
	// was not available, which does not invalidate symbol impact or test selection.
	BlastSignalOwnersUnavailable BlastSignalClass = iota
	// BlastSignalOutsideEverySymbol means changed lines fell outside every
	// indexed symbol in an indexed file (e.g. imports, attributes, doc comments).
	// prgate treats this as advisory by default (or Degraded under strict mode);
	// dctestselect widens selection to the owning crate or Go package.
	BlastSignalOutsideEverySymbol
	// BlastSignalCapLimit means the inbound impact or affected-tests walk
	// stopped at a configured cap (impact_incomplete, affected_tests_incomplete).
	// The result is a lower bound: prgate degrades unless full-suite fallback is
	// verified; dctestselect keeps the narrow selection for the fast phase when
	// the full suite gates, and scopeCmd forces the full suite to run.
	BlastSignalCapLimit
	// BlastSignalNoPostImageBinary means a binary file had no post-image lines.
	// prgate treats this as an advisory notice; dctestselect escalates to full
	// suite because binary changes cannot be safely narrowed.
	BlastSignalNoPostImageBinary
	// BlastSignalNoPostImageOther means a non-deleted, non-binary hunk had no
	// post-image lines. prgate degrades unless full-suite fallback is verified;
	// dctestselect escalates to full suite.
	BlastSignalNoPostImageOther
	// BlastSignalHardFailure is a non-waivable completeness or attribution
	// integrity failure: partial_coverage, file_not_indexed, file_renamed,
	// deleted no_post_image_lines, basis_mismatch, content_unavailable,
	// beyond_end_of_file, unexplained Complete==false, a byte-budget cut
	// (result_truncated), or any unknown kind/reason.
	// Both prgate and dctestselect fail closed on this class.
	BlastSignalHardFailure
)

// BlastSignalKind identifies the specific normalized cause of a BlastSignal.
type BlastSignalKind string

const (
	BlastSignalKindImpactIncomplete      BlastSignalKind = "impact_incomplete"
	BlastSignalKindTestsIncomplete       BlastSignalKind = "affected_tests_incomplete"
	BlastSignalKindOwnersUnavailable     BlastSignalKind = "owners_unavailable"
	BlastSignalKindPartialCoverage       BlastSignalKind = "partial_coverage"
	BlastSignalKindUnknownUnavailable    BlastSignalKind = "unknown_unavailable"
	BlastSignalKindOutsideEverySymbol    BlastSignalKind = "outside_every_symbol"
	BlastSignalKindFileDeleted           BlastSignalKind = "file_deleted"
	BlastSignalKindNoPostImageBinary     BlastSignalKind = "no_post_image_binary"
	BlastSignalKindNoPostImageLines      BlastSignalKind = "no_post_image_lines"
	BlastSignalKindFileRenamed           BlastSignalKind = "file_renamed"
	BlastSignalKindFileNotIndexed        BlastSignalKind = "file_not_indexed"
	BlastSignalKindBasisMismatch         BlastSignalKind = "basis_mismatch"
	BlastSignalKindContentUnavailable    BlastSignalKind = "content_unavailable"
	BlastSignalKindBeyondEndOfFile       BlastSignalKind = "beyond_end_of_file"
	BlastSignalKindUnknownUnattributed   BlastSignalKind = "unknown_unattributed"
	BlastSignalKindIncompleteUnexplained BlastSignalKind = "incomplete_unexplained"
	// BlastSignalKindResultTruncated: devmap cut lists out of the answer to fit
	// a JSON byte budget (Blast.Truncation).
	BlastSignalKindResultTruncated BlastSignalKind = "result_truncated"
)

// BlastSignal is one classified completeness finding from a DevMap blast.
type BlastSignal struct {
	Class   BlastSignalClass
	Kind    BlastSignalKind
	RawKind string          // original unavailable kind or unattributed reason
	Path    string          // repository path for unattributed signals
	Status  string          // original status for no_post_image_lines
	Depth   *int            // depth cap for impact_incomplete
	Reached *int            // symbols reached for impact_incomplete
	Found   *int            // tests found for affected_tests_incomplete
	Reason  string          // producer's reason for an unavailable entry, as sent (see BlastReasonText)
	Raw     json.RawMessage // raw unavailable entry when present
}

// BlastClassification is the canonical fail-closed classification of a blast's
// completeness signals, shared by prgate and dctestselect.
type BlastClassification struct {
	// UnattributedMismatch is true when Unavailable contains change_unattributed
	// without any Unattributed entries, or Unattributed is non-empty without
	// change_unattributed in Unavailable.
	UnattributedMismatch bool
	Signals              []BlastSignal
}

// IsBenignUnattributed reports whether an unattributed range is a benign
// non-symbol edit that dc-regress keeps in unattributed for transparency
// without emitting change_unattributed or flipping complete to false.
//
// Mirrors rust/dc-regress/src/blast.rs::is_benign_unattributed:
//   - outside_every_symbol with non_symbol_kind "whitespace" or "comment" -> true
//   - outside_every_symbol with non_symbol_kind "import" -> hasSeeds
//   - everything else (including empty or unknown non_symbol_kind) -> false
func IsBenignUnattributed(u BlastUnattributed, hasSeeds bool) bool {
	if u.Reason != "outside_every_symbol" {
		return false
	}
	switch u.NonSymbolKind {
	case "whitespace", "comment":
		return true
	case "import":
		return hasSeeds
	default:
		return false
	}
}

// ClassifyCompleteness classifies this blast's completeness signals using the
// canonical fail-closed policy.
//
// An answer cut to fit a byte budget adds result_truncated, a hard failure,
// whatever the producer's own completeness words say. When the cut may have
// reached the lists the cross-checks compare, a disagreement between them (or
// complete=false with no cause left to read) is the cut's doing, and is not
// reported as the producer contradicting itself.
func (b *Blast) ClassifyCompleteness() BlastClassification {
	tr := b.Truncation
	if tr == nil {
		return ClassifyBlastCompleteness(b.Complete, b.Unavailable, b.Unattributed, len(b.Seeds) > 0)
	}
	comparable := !tr.Cut("/unavailable") && !tr.Cut("/unattributed") && !tr.Cut("/seeds")
	cls := classifyBlastCompleteness(b.Complete, b.Unavailable, b.Unattributed, len(b.Seeds) > 0, comparable)
	if !cls.UnattributedMismatch {
		cls.Signals = append(cls.Signals, BlastSignal{
			Class: BlastSignalHardFailure,
			Kind:  BlastSignalKindResultTruncated,
		})
	}
	return cls
}

// ClassifyBlastCompleteness classifies DevMap blast completeness signals using
// one canonical fail-closed policy shared between prgate and dctestselect:
//
//   - change_unattributed presence must agree with whether any non-benign
//     unattributed entries exist (per IsBenignUnattributed).
//   - owners_unavailable -> BlastSignalOwnersUnavailable.
//   - non-benign outside_every_symbol -> BlastSignalOutsideEverySymbol.
//   - impact_incomplete, affected_tests_incomplete -> BlastSignalCapLimit.
//   - binary no_post_image_lines -> BlastSignalNoPostImageBinary.
//   - non-deleted, non-binary no_post_image_lines -> BlastSignalNoPostImageOther.
//   - partial_coverage, file_not_indexed, file_renamed, deleted
//     no_post_image_lines, basis_mismatch, content_unavailable,
//     beyond_end_of_file, unexplained !complete, and any unknown unavailable or
//     unattributed kind -> BlastSignalHardFailure.
func ClassifyBlastCompleteness(complete bool, unavailable []BlastUnavailable, unattributed []BlastUnattributed, hasSeeds bool) BlastClassification {
	return classifyBlastCompleteness(complete, unavailable, unattributed, hasSeeds, true)
}

// classifyBlastCompleteness is ClassifyBlastCompleteness with its checks of one
// list against another made only when crossCheck says the lists are whole.
func classifyBlastCompleteness(complete bool, unavailable []BlastUnavailable, unattributed []BlastUnattributed, hasSeeds, crossCheck bool) BlastClassification {
	hasChangeUnattrib := false
	for _, u := range unavailable {
		if u.Kind == "change_unattributed" {
			hasChangeUnattrib = true
			break
		}
	}
	hasSignificantUnattrib := false
	for _, u := range unattributed {
		if !IsBenignUnattributed(u, hasSeeds) {
			hasSignificantUnattrib = true
			break
		}
	}
	if crossCheck && hasChangeUnattrib != hasSignificantUnattrib {
		return BlastClassification{UnattributedMismatch: true}
	}

	signals := make([]BlastSignal, 0, len(unavailable)+len(unattributed))

	for _, u := range unavailable {
		switch u.Kind {
		case "impact_incomplete":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalCapLimit,
				Kind:    BlastSignalKindImpactIncomplete,
				RawKind: u.Kind,
				Depth:   u.Depth,
				Reached: u.Reached,
				Found:   u.Found,
				Reason:  u.Reason,
				Raw:     u.Raw,
			})
		case "affected_tests_incomplete":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalCapLimit,
				Kind:    BlastSignalKindTestsIncomplete,
				RawKind: u.Kind,
				Depth:   u.Depth,
				Reached: u.Reached,
				Found:   u.Found,
				Reason:  u.Reason,
				Raw:     u.Raw,
			})
		case "owners_unavailable":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalOwnersUnavailable,
				Kind:    BlastSignalKindOwnersUnavailable,
				RawKind: u.Kind,
				Found:   u.Found,
				Reason:  u.Reason,
				Raw:     u.Raw,
			})
		case "change_unattributed":
			// Resolved per-entry via unattributed below.
		case "partial_coverage":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalHardFailure,
				Kind:    BlastSignalKindPartialCoverage,
				RawKind: u.Kind,
				Found:   u.Found,
				Reason:  u.Reason,
				Raw:     u.Raw,
			})
		default:
			signals = append(signals, BlastSignal{
				Class:   BlastSignalHardFailure,
				Kind:    BlastSignalKindUnknownUnavailable,
				RawKind: u.Kind,
				Found:   u.Found,
				Reason:  u.Reason,
				Raw:     u.Raw,
			})
		}
	}

	for _, u := range unattributed {
		if IsBenignUnattributed(u, hasSeeds) {
			continue
		}
		switch u.Reason {
		case "outside_every_symbol":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalOutsideEverySymbol,
				Kind:    BlastSignalKindOutsideEverySymbol,
				RawKind: u.Reason,
				Path:    u.Path,
			})
		case "no_post_image_lines":
			switch u.Status {
			case "deleted":
				signals = append(signals, BlastSignal{
					Class:   BlastSignalHardFailure,
					Kind:    BlastSignalKindFileDeleted,
					RawKind: u.Reason,
					Path:    u.Path,
					Status:  u.Status,
				})
			case "binary":
				signals = append(signals, BlastSignal{
					Class:   BlastSignalNoPostImageBinary,
					Kind:    BlastSignalKindNoPostImageBinary,
					RawKind: u.Reason,
					Path:    u.Path,
					Status:  u.Status,
				})
			default:
				signals = append(signals, BlastSignal{
					Class:   BlastSignalNoPostImageOther,
					Kind:    BlastSignalKindNoPostImageLines,
					RawKind: u.Reason,
					Path:    u.Path,
					Status:  u.Status,
				})
			}
		case "file_renamed":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalHardFailure,
				Kind:    BlastSignalKindFileRenamed,
				RawKind: u.Reason,
				Path:    u.Path,
			})
		case "file_not_indexed":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalHardFailure,
				Kind:    BlastSignalKindFileNotIndexed,
				RawKind: u.Reason,
				Path:    u.Path,
			})
		case "basis_mismatch":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalHardFailure,
				Kind:    BlastSignalKindBasisMismatch,
				RawKind: u.Reason,
				Path:    u.Path,
			})
		case "content_unavailable":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalHardFailure,
				Kind:    BlastSignalKindContentUnavailable,
				RawKind: u.Reason,
				Path:    u.Path,
			})
		case "beyond_end_of_file":
			signals = append(signals, BlastSignal{
				Class:   BlastSignalHardFailure,
				Kind:    BlastSignalKindBeyondEndOfFile,
				RawKind: u.Reason,
				Path:    u.Path,
			})
		default:
			signals = append(signals, BlastSignal{
				Class:   BlastSignalHardFailure,
				Kind:    BlastSignalKindUnknownUnattributed,
				RawKind: u.Reason,
				Path:    u.Path,
			})
		}
	}

	// Fail closed if DevMap reported Complete=false without any explained cause.
	if crossCheck && !complete && len(unavailable) == 0 && !hasSignificantUnattrib {
		signals = append(signals, BlastSignal{
			Class: BlastSignalHardFailure,
			Kind:  BlastSignalKindIncompleteUnexplained,
		})
	}

	return BlastClassification{Signals: signals}
}
