package devmap

import "testing"

func TestClassifyBlastCompleteness(t *testing.T) {
	depth, reached := 3, 250

	t.Run("clean complete blast", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(true, nil, nil)
		if cls.UnattributedMismatch || len(cls.Signals) != 0 {
			t.Fatalf("got %+v, want empty clean classification", cls)
		}
	})

	t.Run("unexplained incomplete blast", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(false, nil, nil)
		if cls.UnattributedMismatch || len(cls.Signals) != 1 {
			t.Fatalf("got %+v, want 1 signal", cls)
		}
		if cls.Signals[0].Class != BlastSignalHardFailure || cls.Signals[0].Kind != BlastSignalKindIncompleteUnexplained {
			t.Fatalf("got %+v, want hard failure incomplete_unexplained", cls.Signals[0])
		}
	})

	t.Run("change_unattributed mismatch without entries", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(false, []BlastUnavailable{{Kind: "change_unattributed"}}, nil)
		if !cls.UnattributedMismatch {
			t.Fatalf("expected UnattributedMismatch=true, got %+v", cls)
		}
	})

	t.Run("unattributed entries without change_unattributed", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(false, nil, []BlastUnattributed{{Path: "pkg/a.go", Reason: "outside_every_symbol"}})
		if !cls.UnattributedMismatch {
			t.Fatalf("expected UnattributedMismatch=true, got %+v", cls)
		}
	})

	unavailableCases := []struct {
		kind      string
		wantClass BlastSignalClass
		wantKind  BlastSignalKind
	}{
		{"impact_incomplete", BlastSignalCapLimit, BlastSignalKindImpactIncomplete},
		{"affected_tests_incomplete", BlastSignalCapLimit, BlastSignalKindTestsIncomplete},
		{"owners_unavailable", BlastSignalOwnersUnavailable, BlastSignalKindOwnersUnavailable},
		{"partial_coverage", BlastSignalHardFailure, BlastSignalKindPartialCoverage},
		{"changed_files_capped", BlastSignalHardFailure, BlastSignalKindUnknownUnavailable},
		{"future_unknown_kind", BlastSignalHardFailure, BlastSignalKindUnknownUnavailable},
		{"", BlastSignalHardFailure, BlastSignalKindUnknownUnavailable},
	}
	for _, tc := range unavailableCases {
		t.Run("unavailable_"+tc.kind, func(t *testing.T) {
			cls := ClassifyBlastCompleteness(false, []BlastUnavailable{{Kind: tc.kind, Depth: &depth, Reached: &reached}}, nil)
			if cls.UnattributedMismatch || len(cls.Signals) != 1 {
				t.Fatalf("got %+v, want 1 signal", cls)
			}
			sig := cls.Signals[0]
			if sig.Class != tc.wantClass || sig.Kind != tc.wantKind || sig.RawKind != tc.kind {
				t.Fatalf("got %+v, want class=%v kind=%s raw=%q", sig, tc.wantClass, tc.wantKind, tc.kind)
			}
		})
	}

	unattributedCases := []struct {
		name      string
		reason    string
		status    string
		wantClass BlastSignalClass
		wantKind  BlastSignalKind
	}{
		{"outside_every_symbol", "outside_every_symbol", "", BlastSignalOutsideEverySymbol, BlastSignalKindOutsideEverySymbol},
		{"no_post_image_deleted", "no_post_image_lines", "deleted", BlastSignalHardFailure, BlastSignalKindFileDeleted},
		{"no_post_image_binary", "no_post_image_lines", "binary", BlastSignalNoPostImageBinary, BlastSignalKindNoPostImageBinary},
		{"no_post_image_other", "no_post_image_lines", "", BlastSignalNoPostImageOther, BlastSignalKindNoPostImageLines},
		{"no_post_image_modified", "no_post_image_lines", "modified", BlastSignalNoPostImageOther, BlastSignalKindNoPostImageLines},
		{"file_renamed", "file_renamed", "", BlastSignalHardFailure, BlastSignalKindFileRenamed},
		{"file_not_indexed", "file_not_indexed", "", BlastSignalHardFailure, BlastSignalKindFileNotIndexed},
		{"basis_mismatch", "basis_mismatch", "", BlastSignalHardFailure, BlastSignalKindBasisMismatch},
		{"content_unavailable", "content_unavailable", "", BlastSignalHardFailure, BlastSignalKindContentUnavailable},
		{"beyond_end_of_file", "beyond_end_of_file", "", BlastSignalHardFailure, BlastSignalKindBeyondEndOfFile},
		{"unknown_reason", "future_unknown_reason", "", BlastSignalHardFailure, BlastSignalKindUnknownUnattributed},
		{"empty_reason", "", "", BlastSignalHardFailure, BlastSignalKindUnknownUnattributed},
	}
	for _, tc := range unattributedCases {
		t.Run("unattributed_"+tc.name, func(t *testing.T) {
			cls := ClassifyBlastCompleteness(
				false,
				[]BlastUnavailable{{Kind: "change_unattributed"}},
				[]BlastUnattributed{{Path: "pkg/x.go", Reason: tc.reason, Status: tc.status}},
			)
			if cls.UnattributedMismatch || len(cls.Signals) != 1 {
				t.Fatalf("got %+v, want 1 signal", cls)
			}
			sig := cls.Signals[0]
			if sig.Class != tc.wantClass || sig.Kind != tc.wantKind || sig.RawKind != tc.reason || sig.Path != "pkg/x.go" {
				t.Fatalf("got %+v, want class=%v kind=%s raw=%q path=pkg/x.go", sig, tc.wantClass, tc.wantKind, tc.reason)
			}
		})
	}
}
