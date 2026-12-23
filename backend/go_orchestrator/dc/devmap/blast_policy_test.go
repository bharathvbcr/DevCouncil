package devmap

import "testing"

func TestClassifyBlastCompleteness(t *testing.T) {
	depth, reached := 3, 250

	t.Run("clean complete blast", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(true, nil, nil, false)
		if cls.UnattributedMismatch || len(cls.Signals) != 0 {
			t.Fatalf("got %+v, want empty clean classification", cls)
		}
	})

	t.Run("unexplained incomplete blast", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(false, nil, nil, false)
		if cls.UnattributedMismatch || len(cls.Signals) != 1 {
			t.Fatalf("got %+v, want 1 signal", cls)
		}
		if cls.Signals[0].Class != BlastSignalHardFailure || cls.Signals[0].Kind != BlastSignalKindIncompleteUnexplained {
			t.Fatalf("got %+v, want hard failure incomplete_unexplained", cls.Signals[0])
		}
	})

	t.Run("change_unattributed mismatch without entries", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(false, []BlastUnavailable{{Kind: "change_unattributed"}}, nil, false)
		if !cls.UnattributedMismatch {
			t.Fatalf("expected UnattributedMismatch=true, got %+v", cls)
		}
	})

	t.Run("unattributed entries without change_unattributed", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(false, nil, []BlastUnattributed{{Path: "pkg/a.go", Reason: "outside_every_symbol"}}, false)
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
			cls := ClassifyBlastCompleteness(false, []BlastUnavailable{{Kind: tc.kind, Depth: &depth, Reached: &reached}}, nil, false)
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
				false,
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

func TestIsBenignUnattributedAndCompletenessExemption(t *testing.T) {
	t.Run("benign_whitespace_and_comment_complete", func(t *testing.T) {
		for _, kind := range []string{"whitespace", "comment"} {
			for _, hasSeeds := range []bool{false, true} {
				u := BlastUnattributed{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: kind}
				if !IsBenignUnattributed(u, hasSeeds) {
					t.Fatalf("IsBenignUnattributed(%q, hasSeeds=%t) = false, want true", kind, hasSeeds)
				}
				cls := ClassifyBlastCompleteness(true, nil, []BlastUnattributed{u}, hasSeeds)
				if cls.UnattributedMismatch || len(cls.Signals) != 0 {
					t.Fatalf("kind=%q hasSeeds=%t: got %+v, want clean classification", kind, hasSeeds, cls)
				}
			}
		}
	})

	t.Run("seeded_import_is_benign", func(t *testing.T) {
		u := BlastUnattributed{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "import"}
		if !IsBenignUnattributed(u, true) {
			t.Fatal("IsBenignUnattributed(import, hasSeeds=true) = false, want true")
		}
		cls := ClassifyBlastCompleteness(true, nil, []BlastUnattributed{u}, true)
		if cls.UnattributedMismatch || len(cls.Signals) != 0 {
			t.Fatalf("seeded import: got %+v, want clean classification", cls)
		}
	})

	t.Run("unseeded_import_is_non_benign", func(t *testing.T) {
		u := BlastUnattributed{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "import"}
		if IsBenignUnattributed(u, false) {
			t.Fatal("IsBenignUnattributed(import, hasSeeds=false) = true, want false")
		}
		// Without change_unattributed -> mismatch.
		cls := ClassifyBlastCompleteness(true, nil, []BlastUnattributed{u}, false)
		if !cls.UnattributedMismatch {
			t.Fatalf("unseeded import without change_unattributed: got %+v, want UnattributedMismatch", cls)
		}
		// With change_unattributed -> outside_every_symbol signal.
		cls = ClassifyBlastCompleteness(false, []BlastUnavailable{{Kind: "change_unattributed"}}, []BlastUnattributed{u}, false)
		if cls.UnattributedMismatch || len(cls.Signals) != 1 || cls.Signals[0].Kind != BlastSignalKindOutsideEverySymbol {
			t.Fatalf("unseeded import with change_unattributed: got %+v, want outside_every_symbol signal", cls)
		}
	})

	t.Run("unknown_non_symbol_kind_fails_closed", func(t *testing.T) {
		u := BlastUnattributed{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "future_attribute"}
		if IsBenignUnattributed(u, true) {
			t.Fatal("IsBenignUnattributed(future_attribute, hasSeeds=true) = true, want false")
		}
		cls := ClassifyBlastCompleteness(true, nil, []BlastUnattributed{u}, true)
		if !cls.UnattributedMismatch {
			t.Fatalf("unknown non_symbol_kind without change_unattributed: got %+v, want UnattributedMismatch", cls)
		}
	})

	t.Run("non_outside_reason_with_non_symbol_kind_fails_closed", func(t *testing.T) {
		u := BlastUnattributed{Path: "pkg/a.go", Reason: "file_not_indexed", NonSymbolKind: "whitespace"}
		if IsBenignUnattributed(u, true) {
			t.Fatal("code file_not_indexed must never be benign")
		}
	})

	t.Run("seeded_non_code_file_not_indexed_is_benign", func(t *testing.T) {
		for _, p := range []string{"README.md", "docs/guide.md", "Cargo.lock", ".gitignore", "config/app.yaml"} {
			u := BlastUnattributed{Path: p, Reason: "file_not_indexed"}
			if !IsBenignUnattributed(u, true) {
				t.Fatalf("IsBenignUnattributed(file_not_indexed %q, hasSeeds=true) = false, want true", p)
			}
			cls := ClassifyBlastCompleteness(true, nil, []BlastUnattributed{u}, true)
			if cls.UnattributedMismatch || len(cls.Signals) != 0 {
				t.Fatalf("seeded non-code %q: got %+v, want clean classification", p, cls)
			}
			if IsBenignUnattributed(u, false) {
				t.Fatalf("IsBenignUnattributed(file_not_indexed %q, hasSeeds=false) = true, want false", p)
			}
		}
	})

	t.Run("mixed_benign_and_non_benign_emits_only_non_benign", func(t *testing.T) {
		unattrib := []BlastUnattributed{
			{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "whitespace"},
			{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "comment"},
			{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "import"},
			{Path: "pkg/b.go", Reason: "outside_every_symbol"},
		}
		cls := ClassifyBlastCompleteness(false, []BlastUnavailable{{Kind: "change_unattributed"}}, unattrib, true)
		if cls.UnattributedMismatch || len(cls.Signals) != 1 {
			t.Fatalf("mixed: got %+v, want 1 signal for non-benign entry", cls)
		}
		if cls.Signals[0].Kind != BlastSignalKindOutsideEverySymbol || cls.Signals[0].Path != "pkg/b.go" {
			t.Fatalf("mixed signal = %+v, want outside_every_symbol for pkg/b.go", cls.Signals[0])
		}
	})

	t.Run("benign_only_with_change_unattributed_is_mismatch", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(
			false,
			[]BlastUnavailable{{Kind: "change_unattributed"}},
			[]BlastUnattributed{{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "comment"}},
			true,
		)
		if !cls.UnattributedMismatch {
			t.Fatalf("benign only with change_unattributed: got %+v, want UnattributedMismatch", cls)
		}
	})

	t.Run("benign_only_with_complete_false_and_no_unavailable_is_unexplained", func(t *testing.T) {
		cls := ClassifyBlastCompleteness(
			false,
			nil,
			[]BlastUnattributed{{Path: "pkg/a.go", Reason: "outside_every_symbol", NonSymbolKind: "whitespace"}},
			true,
		)
		if cls.UnattributedMismatch || len(cls.Signals) != 1 {
			t.Fatalf("got %+v, want 1 unexplained incomplete signal", cls)
		}
		if cls.Signals[0].Class != BlastSignalHardFailure || cls.Signals[0].Kind != BlastSignalKindIncompleteUnexplained {
			t.Fatalf("got %+v, want BlastSignalKindIncompleteUnexplained", cls.Signals[0])
		}
	})
}
