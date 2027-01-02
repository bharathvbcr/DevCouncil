package devmap

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcgrep"
)

func TestStorePathsAndStackedWorktreeDetection(t *testing.T) {
	t.Run("standalone_devmap_sqlite", func(t *testing.T) {
		root := t.TempDir()
		t.Setenv(DevmapHomeEnv, "")
		if HasStore(root) {
			t.Fatal("expected HasStore=false for empty repo")
		}
		dbPath := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
		if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(dbPath, []byte("sqlite"), 0o600); err != nil {
			t.Fatal(err)
		}
		if got := StorePath(root); got != dbPath {
			t.Fatalf("StorePath = %q, want %q", got, dbPath)
		}
		if !HasStore(root) {
			t.Fatal("expected HasStore=true when devmap.sqlite exists")
		}
	})

	t.Run("legacy_devcouncil_devmap_sqlite", func(t *testing.T) {
		root := t.TempDir()
		t.Setenv(DevmapHomeEnv, "")
		dbPath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
		if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(dbPath, []byte("sqlite"), 0o600); err != nil {
			t.Fatal(err)
		}
		if got := StorePath(root); got != dbPath {
			t.Fatalf("StorePath = %q, want %q", got, dbPath)
		}
		if !HasStore(root) {
			t.Fatal("expected HasStore=true for legacy .devcouncil/codeintel/devmap.sqlite")
		}
	})

	t.Run("stacked_worktree_delta_and_lease", func(t *testing.T) {
		root := t.TempDir()
		t.Setenv(DevmapHomeEnv, "")
		leasePath := filepath.Join(root, ".devmap", "codeintel", "stack_lease.json")
		if err := os.MkdirAll(filepath.Dir(leasePath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(leasePath, []byte(`{"base":"main"}`), 0o600); err != nil {
			t.Fatal(err)
		}
		if got, ok := ResolveExistingStorePath(root); !ok || got != leasePath {
			t.Fatalf("ResolveExistingStorePath = (%q, %v), want (%q, true)", got, ok, leasePath)
		}

		deltaPath := filepath.Join(root, ".devmap", "codeintel", "delta.sqlite")
		if err := os.WriteFile(deltaPath, []byte("delta"), 0o600); err != nil {
			t.Fatal(err)
		}
		if got, ok := ResolveExistingStorePath(root); !ok || got != deltaPath {
			t.Fatalf("ResolveExistingStorePath with delta = (%q, %v), want (%q, true)", got, ok, deltaPath)
		}
	})

	t.Run("devmap_home_override", func(t *testing.T) {
		root := t.TempDir()
		home := t.TempDir()
		t.Setenv(DevmapHomeEnv, home)
		dbPath := filepath.Join(ScopedHomeStateDir(home, root), "codeintel", "devmap.sqlite")
		if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(dbPath, []byte("sqlite"), 0o600); err != nil {
			t.Fatal(err)
		}
		if got := StorePath(root); got != dbPath {
			t.Fatalf("StorePath with DEVMAP_HOME = %q, want %q", got, dbPath)
		}
		if !HasStore(root) {
			t.Fatal("expected HasStore=true with DEVMAP_HOME")
		}
	})
}

func TestCompletenessEnvelopeFromBlastFailClosed(t *testing.T) {
	clean := CompletenessEnvelopeFromBlast(&Blast{Complete: true})
	if !clean.Complete || clean.IsWalkIncomplete() || clean.Truncated || clean.Stale || len(clean.DegradedReasons) != 0 {
		t.Fatalf("clean blast envelope = %+v, want complete=true", clean)
	}
	if clean.SchemaVersion != CompletenessEnvelopeSchemaVersion {
		t.Fatalf("SchemaVersion = %d, want %d", clean.SchemaVersion, CompletenessEnvelopeSchemaVersion)
	}

	cases := []struct {
		name           string
		blast          *Blast
		wantWalkInc    bool
		wantTruncated  bool
		wantReasonPart string
		wantUnattrib   int
	}{
		{
			name:           "nil_blast",
			blast:          nil,
			wantWalkInc:    true,
			wantReasonPart: "blast_unavailable",
		},
		{
			name:           "unexplained_complete_false",
			blast:          &Blast{Complete: false},
			wantWalkInc:    true,
			wantReasonPart: "blast_incomplete_unexplained",
		},
		{
			name: "partial_coverage",
			blast: &Blast{
				Complete:    false,
				Unavailable: []BlastUnavailable{{Kind: "partial_coverage"}},
			},
			wantWalkInc:    true,
			wantTruncated:  true,
			wantReasonPart: "blast_partial_coverage",
		},
		{
			name: "unknown_unavailable_kind",
			blast: &Blast{
				Complete:    false,
				Unavailable: []BlastUnavailable{{Kind: "future_graph_limit"}},
			},
			wantWalkInc:    true,
			wantReasonPart: "blast_unknown_unavailable:future_graph_limit",
		},
		{
			name: "unknown_unattributed_reason",
			blast: &Blast{
				Complete:     false,
				Unavailable:  []BlastUnavailable{{Kind: "change_unattributed"}},
				Unattributed: []BlastUnattributed{{Path: "pkg/new.go", Reason: "future_parser_gap"}},
			},
			wantWalkInc:    true,
			wantReasonPart: "blast_unknown_unattributed:future_parser_gap",
			wantUnattrib:   1,
		},
		{
			name: "unattributed_mismatch",
			blast: &Blast{
				Complete:     false,
				Unattributed: []BlastUnattributed{{Path: "pkg/a.go", Reason: "file_not_indexed"}},
			},
			wantWalkInc:    true,
			wantReasonPart: "blast_unattributed_mismatch",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			env := CompletenessEnvelopeFromBlast(tc.blast)
			if env.Complete {
				t.Fatalf("expected Complete=false, got %+v", env)
			}
			if env.IsWalkIncomplete() != tc.wantWalkInc {
				t.Fatalf("WalkIncomplete = %v, want %v (env=%+v)", env.IsWalkIncomplete(), tc.wantWalkInc, env)
			}
			if env.Truncated != tc.wantTruncated {
				t.Fatalf("Truncated = %v, want %v (env=%+v)", env.Truncated, tc.wantTruncated, env)
			}
			if !slices.Contains(env.DegradedReasons, tc.wantReasonPart) {
				t.Fatalf("DegradedReasons = %v, want %q", env.DegradedReasons, tc.wantReasonPart)
			}
			if len(env.Unattributed) != tc.wantUnattrib {
				t.Fatalf("len(Unattributed) = %d, want %d (%+v)", len(env.Unattributed), tc.wantUnattrib, env.Unattributed)
			}
		})
	}
}

func TestCompletenessEnvelopeFromAdvancedExploreFlags(t *testing.T) {
	healthy := &Status{GenerationID: 5, NodeCount: 10, IsFresh: true}
	cleanPayload := json.RawMessage(`{
		"definitions": {"items": [], "resolution": "Available", "shown": 0, "total": 0, "hidden": 0, "truncated": false},
		"blast_radius": {"layers": {"items": [], "resolution": "Available", "shown": 0, "total": 0, "hidden": 0, "truncated": false}}
	}`)
	clean := CompletenessEnvelopeFromAdvancedResult(AdvancedResult{Data: cleanPayload, Index: healthy})
	if !clean.Complete || clean.IsWalkIncomplete() || clean.Truncated || clean.Stale {
		t.Fatalf("clean explore envelope = %+v, want complete=true", clean)
	}

	cases := []struct {
		name          string
		payload       string
		status        *Status
		wantWalkInc   bool
		wantTruncated bool
		wantStale     bool
	}{
		{
			name:        "walk_incomplete_string",
			status:      healthy,
			payload:     `{"definitions":{"items":[{"callers":{"items":[],"walk_incomplete":"depth cap"}}],"truncated":false}}`,
			wantWalkInc: true,
		},
		{
			name:          "truncated_true",
			status:        healthy,
			payload:       `{"definitions":{"items":[],"truncated":true,"hidden":0}}`,
			wantTruncated: true,
		},
		{
			name:          "hidden_positive",
			status:        healthy,
			payload:       `{"definitions":{"items":[],"truncated":false,"hidden":3}}`,
			wantTruncated: true,
		},
		{
			name:        "stale_true",
			status:      healthy,
			payload:     `{"definitions":{"items":[],"stale":true}}`,
			wantWalkInc: true,
			wantStale:   true,
		},
		{
			name:        "degraded_list",
			status:      healthy,
			payload:     `{"definitions":{"items":[],"degraded":["resolver_timeout"]}}`,
			wantWalkInc: true,
		},
		{
			name:        "resolution_unavailable",
			status:      healthy,
			payload:     `{"definitions":{"items":[],"resolution":{"Unavailable":"no_edges"}}}`,
			wantWalkInc: true,
		},
		{
			name:        "stale_status",
			status:      &Status{GenerationID: 5, NodeCount: 10, IsFresh: false},
			payload:     string(cleanPayload),
			wantWalkInc: true,
			wantStale:   true,
		},
		{
			name:        "malformed_json",
			status:      healthy,
			payload:     `{invalid`,
			wantWalkInc: true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			env := CompletenessEnvelopeFromAdvancedResult(AdvancedResult{
				Data:  json.RawMessage(tc.payload),
				Index: tc.status,
			})
			if env.Complete {
				t.Fatalf("expected Complete=false, got %+v", env)
			}
			if env.IsWalkIncomplete() != tc.wantWalkInc {
				t.Fatalf("WalkIncomplete = %v, want %v (%+v)", env.IsWalkIncomplete(), tc.wantWalkInc, env)
			}
			if env.Truncated != tc.wantTruncated {
				t.Fatalf("Truncated = %v, want %v (%+v)", env.Truncated, tc.wantTruncated, env)
			}
			if env.Stale != tc.wantStale {
				t.Fatalf("Stale = %v, want %v (%+v)", env.Stale, tc.wantStale, env)
			}
		})
	}
}

func TestCompletenessEnvelopeFromDiagnosticsAndObservationFacts(t *testing.T) {
	errEnv := CompletenessEnvelopeFromDiagnostics(nil, errors.New("boom"))
	if errEnv.Complete || !errEnv.IsWalkIncomplete() {
		t.Fatalf("error diagnostics envelope = %+v, want incomplete", errEnv)
	}

	cleanDiag := &Diagnostics{
		SchemaVersion: 1,
		Resolution:    json.RawMessage(`"Available"`),
		GraphIntel:    DiagnosticsGraphIntel{HotspotsComputed: true},
	}
	cleanEnv := CompletenessEnvelopeFromDiagnostics(cleanDiag, nil)
	if !cleanEnv.Complete {
		t.Fatalf("clean diagnostics envelope = %+v, want complete", cleanEnv)
	}

	degradedDiag := &Diagnostics{
		SchemaVersion: 1,
		Resolution:    json.RawMessage(`"Available"`),
		Dead:          DiagnosticsDead{WalkIncomplete: "node cap", Truncated: true},
		GraphIntel:    DiagnosticsGraphIntel{HotspotsComputed: false},
	}
	degEnv := CompletenessEnvelopeFromDiagnostics(degradedDiag, nil)
	if degEnv.Complete || !degEnv.IsWalkIncomplete() || !degEnv.Truncated {
		t.Fatalf("degraded diagnostics envelope = %+v, want walk_incomplete+truncated", degEnv)
	}

	facts := degEnv.ObservationFacts()
	if facts[FactCompletenessSchemaVersion] != CompletenessEnvelopeSchemaVersion {
		t.Fatalf("fact schema_version = %v", facts[FactCompletenessSchemaVersion])
	}
	if facts[FactCompletenessComplete] != false {
		t.Fatalf("fact complete = %v, want false", facts[FactCompletenessComplete])
	}
	if got, ok := facts[FactCompletenessWalkIncomplete].(string); !ok || got == "" {
		t.Fatalf("fact walk_incomplete = %#v, want non-empty string", facts[FactCompletenessWalkIncomplete])
	}
	if facts[FactCompletenessTruncated] != true {
		t.Fatalf("fact truncated = %v, want true", facts[FactCompletenessTruncated])
	}
}

type fakeLexicalSearcher struct {
	calls   int
	matches []dcgrep.Match
	delay   time.Duration
}

func (f *fakeLexicalSearcher) Search(ctx context.Context, req dcgrep.Request) (*dcgrep.Result, error) {
	f.calls++
	if f.delay > 0 {
		select {
		case <-time.After(f.delay):
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}
	return &dcgrep.Result{OK: true, Matches: f.matches}, nil
}

func TestAnnotateLexicalFallbackBoundedAndRedactsSecrets(t *testing.T) {
	searcher := &fakeLexicalSearcher{
		matches: []dcgrep.Match{
			{Path: ".env", LineNumber: 1, Line: "VerifyToken=secret"},
			{Path: "tls/server.pem", LineNumber: 2, Line: "VerifyToken"},
			{Path: "pkg/caller/a.go", LineNumber: 12, Line: "VerifyToken()"},
			{Path: "pkg/caller/b.go", LineNumber: 24, Line: "VerifyToken()"},
			{Path: "pkg/caller/c.go", LineNumber: 36, Line: "VerifyToken()"},
		},
	}

	// Complete envelope must NOT invoke dcgrep fallback.
	cleanEnv := DevMapCompletenessEnvelope{SchemaVersion: 1, Complete: true}
	if hits := AnnotateLexicalFallback(context.Background(), searcher, cleanEnv, []string{"pkg/auth.go::VerifyToken"}, LexicalFallbackOptions{}); hits != nil {
		t.Fatalf("expected nil hits on complete envelope, got %+v", hits)
	}
	if searcher.calls != 0 {
		t.Fatalf("expected 0 dcgrep calls on complete envelope, got %d", searcher.calls)
	}

	// Incomplete walk invokes bounded dcgrep fallback, filters secret paths,
	// caps hits, tags StrengthDerived, and never mutates the envelope.
	incEnv := DevMapCompletenessEnvelope{
		SchemaVersion:   CompletenessEnvelopeSchemaVersion,
		Complete:        false,
		WalkIncomplete:  WalkIncompleteReason("blast_impact_incomplete"),
		DegradedReasons: []string{"blast_impact_incomplete"},
	}
	hits := AnnotateLexicalFallback(context.Background(), searcher, incEnv, []string{"pkg/auth.go::VerifyToken"}, LexicalFallbackOptions{
		Timeout: 2 * time.Second,
		MaxHits: 2,
	})
	if len(hits) != 2 {
		t.Fatalf("expected 2 capped hits, got %+v", hits)
	}
	for _, h := range hits {
		if h.Strength != StrengthDerived {
			t.Fatalf("expected Strength=%q, got %q", StrengthDerived, h.Strength)
		}
		if h.FilePath == ".env" || h.FilePath == "tls/server.pem" {
			t.Fatalf("secret path leaked in lexical fallback: %+v", h)
		}
	}
	if incEnv.Complete || !incEnv.IsWalkIncomplete() {
		t.Fatalf("envelope was mutated by lexical fallback: %+v", incEnv)
	}

	// Timeout bound stops slow searches cleanly without erroring or clearing incompleteness.
	slowSearcher := &fakeLexicalSearcher{
		delay:   200 * time.Millisecond,
		matches: []dcgrep.Match{{Path: "pkg/late.go", LineNumber: 1}},
	}
	timedOutHits := AnnotateLexicalFallback(context.Background(), slowSearcher, incEnv, []string{"pkg/auth.go::VerifyToken"}, LexicalFallbackOptions{
		Timeout: 20 * time.Millisecond,
	})
	if len(timedOutHits) != 0 {
		t.Fatalf("expected 0 hits on timeout, got %+v", timedOutHits)
	}
}

func TestCompletenessEnvelopeV1ReplayAndV2Validation(t *testing.T) {
	t.Run("v1_bool_true_replays", func(t *testing.T) {
		raw := []byte(`{"schema_version":1,"complete":false,"walk_incomplete":true,"degraded_reasons":["depth_cap"]}`)
		var env DevMapCompletenessEnvelope
		if err := json.Unmarshal(raw, &env); err != nil {
			t.Fatalf("v1 unmarshal failed: %v", err)
		}
		if env.SchemaVersion != 1 || env.Complete || !env.IsWalkIncomplete() {
			t.Fatalf("unexpected v1 envelope: %+v", env)
		}
		if got := *env.WalkIncomplete; got != "walk_incomplete" {
			t.Fatalf("WalkIncomplete reason = %q, want %q", got, "walk_incomplete")
		}
	})

	t.Run("v1_bool_false_replays", func(t *testing.T) {
		raw := []byte(`{"schema_version":1,"complete":true,"walk_incomplete":false}`)
		var env DevMapCompletenessEnvelope
		if err := json.Unmarshal(raw, &env); err != nil {
			t.Fatalf("v1 unmarshal failed: %v", err)
		}
		if env.SchemaVersion != 1 || !env.Complete || env.IsWalkIncomplete() {
			t.Fatalf("unexpected v1 clean envelope: %+v", env)
		}
	})

	t.Run("v2_nullable_string_roundtrip", func(t *testing.T) {
		orig := DevMapCompletenessEnvelope{
			SchemaVersion:   CompletenessEnvelopeSchemaVersion,
			Complete:        false,
			WalkIncomplete:  WalkIncompleteReason("budget_exhausted"),
			DegradedReasons: []string{"budget_exhausted"},
		}
		data, err := json.Marshal(orig)
		if err != nil {
			t.Fatalf("v2 marshal failed: %v", err)
		}
		var decoded DevMapCompletenessEnvelope
		if err := json.Unmarshal(data, &decoded); err != nil {
			t.Fatalf("v2 unmarshal failed: %v", err)
		}
		if !decoded.IsWalkIncomplete() || *decoded.WalkIncomplete != "budget_exhausted" {
			t.Fatalf("unexpected decoded v2 envelope: %+v", decoded)
		}

		clean := DevMapCompletenessEnvelope{
			SchemaVersion: CompletenessEnvelopeSchemaVersion,
			Complete:      true,
		}
		cleanData, err := json.Marshal(clean)
		if err != nil {
			t.Fatalf("v2 clean marshal failed: %v", err)
		}
		var cleanDecoded DevMapCompletenessEnvelope
		if err := json.Unmarshal(cleanData, &cleanDecoded); err != nil {
			t.Fatalf("v2 clean unmarshal failed: %v", err)
		}
		if cleanDecoded.IsWalkIncomplete() || !cleanDecoded.Complete {
			t.Fatalf("unexpected decoded v2 clean envelope: %+v", cleanDecoded)
		}
	})

	t.Run("v2_rejects_boolean_walk_incomplete", func(t *testing.T) {
		raw := []byte(`{"schema_version":2,"complete":false,"walk_incomplete":true}`)
		var env DevMapCompletenessEnvelope
		if err := json.Unmarshal(raw, &env); err == nil {
			t.Fatalf("expected error for v2 boolean walk_incomplete, got %+v", env)
		}
	})
}
