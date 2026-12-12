package verify_test

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestMutationProvenanceDischargesBoundedWritersAndBlocksGaps(t *testing.T) {
	t.Run("bounded_writers_discharged", func(t *testing.T) {
		in := criterionInput(dc.VerifyMutationProvenance, true, 0, "go test ./...")
		in.MutationProvenance = verify.MutationProvenanceEvidence{
			ByCriterion: map[string]verify.MutationProvenanceResult{
				"AC-1": {
					Target:         "pkg/state.go::State.count",
					AllowedWriters: []string{"pkg/state.go::State.Increment"},
					Envelope: devmap.AccessEnvelope{
						Items: []devmap.AccessItem{
							{SourceSymbol: "pkg/state.go::State.Increment", AccessKind: devmap.AccessWrite},
							{SourceSymbol: "pkg/state.go::State.Get", AccessKind: devmap.AccessReadOnly},
						},
						Resolution: json.RawMessage(`"Available"`),
						Shown:      2, Total: 2, Hidden: 0, Truncated: false, WalkIncomplete: "", UnrecordedSites: 0,
					},
				},
			},
		}
		gaps, meta := verify.Run(context.Background(), in)
		if mpGaps := gapsOfType(gaps, "mutation_provenance_unproven"); len(mpGaps) != 0 {
			t.Fatalf("bounded writers should discharge cleanly, got gaps: %+v", mpGaps)
		}
		if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "verified" {
			t.Fatalf("status = %s, want verified (gaps=%+v)", status, gaps)
		}
	})

	t.Run("read_only_invariant_discharged_when_complete", func(t *testing.T) {
		in := criterionInput(dc.VerifyMutationProvenance, true, 0, "go test ./...")
		in.MutationProvenance = verify.MutationProvenanceEvidence{
			ByCriterion: map[string]verify.MutationProvenanceResult{
				"AC-1": {
					Target:         "pkg/config.go::ImmutableKey",
					AllowedWriters: nil, // zero writers allowed
					Envelope: devmap.AccessEnvelope{
						Items: []devmap.AccessItem{
							{SourceSymbol: "pkg/config.go::ReadKey", AccessKind: devmap.AccessReadOnly},
						},
						Resolution: json.RawMessage(`"Available"`),
						Shown:      1, Total: 1, Hidden: 0, Truncated: false, WalkIncomplete: "", UnrecordedSites: 0,
					},
				},
			},
		}
		gaps, meta := verify.Run(context.Background(), in)
		if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "verified" {
			t.Fatalf("read-only criterion with 0 writers and 0 unrecorded sites should verify, got %s (%+v)", status, gaps)
		}
	})

	t.Run("blocks_on_unexpected_writer", func(t *testing.T) {
		in := criterionInput(dc.VerifyMutationProvenance, true, 0, "go test ./...")
		in.MutationProvenance = verify.MutationProvenanceEvidence{
			ByCriterion: map[string]verify.MutationProvenanceResult{
				"AC-1": {
					Target:         "pkg/state.go::State.count",
					AllowedWriters: []string{"pkg/state.go::State.Increment"},
					Envelope: devmap.AccessEnvelope{
						Items: []devmap.AccessItem{
							{SourceSymbol: "pkg/rogue.go::ResetAll", AccessKind: devmap.AccessWrite},
						},
						Resolution: json.RawMessage(`"Available"`),
						Shown:      1, Total: 1, Hidden: 0, Truncated: false, WalkIncomplete: "", UnrecordedSites: 0,
					},
				},
			},
		}
		gaps, meta := verify.Run(context.Background(), in)
		mpGaps := gapsOfType(gaps, "mutation_provenance_unproven")
		if len(mpGaps) != 1 || !mpGaps[0].Blocking || !strings.Contains(strings.Join(mpGaps[0].Evidence, " "), "unexpected writer") {
			t.Fatalf("expected blocking unexpected-writer gap, got %+v", gaps)
		}
		if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
			t.Fatalf("status = %s, want blocked", status)
		}
	})

	t.Run("blocks_on_unrecorded_sites", func(t *testing.T) {
		in := criterionInput(dc.VerifyMutationProvenance, true, 0, "go test ./...")
		in.MutationProvenance = verify.MutationProvenanceEvidence{
			ByCriterion: map[string]verify.MutationProvenanceResult{
				"AC-1": {
					Target:         "pkg/config.go::ImmutableKey",
					AllowedWriters: nil,
					Envelope: devmap.AccessEnvelope{
						Items:      []devmap.AccessItem{},
						Resolution: json.RawMessage(`"Available"`),
						Shown:      0, Total: 0, Hidden: 0, Truncated: false, WalkIncomplete: "",
						UnrecordedSites: 2,
					},
				},
			},
		}
		gaps, meta := verify.Run(context.Background(), in)
		mpGaps := gapsOfType(gaps, "mutation_provenance_unproven")
		if len(mpGaps) != 1 || !mpGaps[0].Blocking || !strings.Contains(strings.Join(mpGaps[0].Evidence, " "), "unrecorded") {
			t.Fatalf("unrecorded write sites must block discharge, got %+v", gaps)
		}
		if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
			t.Fatalf("status = %s, want blocked", status)
		}
	})

	t.Run("blocks_on_truncated_or_walk_incomplete", func(t *testing.T) {
		for name, env := range map[string]devmap.AccessEnvelope{
			"truncated":       {Items: []devmap.AccessItem{}, Resolution: json.RawMessage(`"Available"`), Shown: 0, Total: 2, Hidden: 2, Truncated: true},
			"walk_incomplete": {Items: []devmap.AccessItem{}, Resolution: json.RawMessage(`"Available"`), Shown: 0, Total: 0, Hidden: 0, WalkIncomplete: "depth limit"},
			"unresolved":      {Items: []devmap.AccessItem{}, Resolution: json.RawMessage(`"NotFound"`), Shown: 0, Total: 0, Hidden: 0},
			"unknown_kind": {
				Items:      []devmap.AccessItem{{SourceSymbol: "pkg/x.go::F", AccessKind: devmap.AccessKind("unknown")}},
				Resolution: json.RawMessage(`"Available"`),
				Shown:      1, Total: 1, Hidden: 0,
			},
		} {
			t.Run(name, func(t *testing.T) {
				in := criterionInput(dc.VerifyMutationProvenance, true, 0, "go test ./...")
				in.MutationProvenance = verify.MutationProvenanceEvidence{
					ByCriterion: map[string]verify.MutationProvenanceResult{
						"AC-1": {Target: "pkg/config.go::ImmutableKey", Envelope: env},
					},
				}
				gaps, meta := verify.Run(context.Background(), in)
				if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
					t.Fatalf("%s must block discharge, got %s (%+v)", name, status, gaps)
				}
			})
		}
	})

	t.Run("blocks_on_older_unsupported_devmap_binary", func(t *testing.T) {
		testsupport.RequireShellFakes(t)
		dir := t.TempDir()
		bin := filepath.Join(dir, "devmap")
		script := "#!/bin/sh\ncase \" $* \" in\n  *\" access --help \"*) echo 'unknown subcommand access' >&2; exit 2;;\nesac\necho '{}'\n"
		if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}
		in := criterionInput(dc.VerifyMutationProvenance, true, 0, "go test ./...")
		in.MutationProvenance = verify.MutationProvenanceEvidence{
			Client: devmap.New(bin, dir),
			Policies: map[string]verify.MutationProvenancePolicy{
				"AC-1": {Target: "pkg/config.go::ImmutableKey"},
			},
		}
		gaps, meta := verify.Run(context.Background(), in)
		mpGaps := gapsOfType(gaps, "mutation_provenance_unproven")
		if len(mpGaps) != 1 || !mpGaps[0].Blocking || !strings.Contains(strings.Join(mpGaps[0].Evidence, " "), "does not support access-provenance") {
			t.Fatalf("older binary must block mutation_provenance criterion, got %+v", gaps)
		}
		if status, _ := verify.StatusFromGaps(gaps, meta.GateMode); status != "blocked" {
			t.Fatalf("status = %s, want blocked", status)
		}
	})
}
