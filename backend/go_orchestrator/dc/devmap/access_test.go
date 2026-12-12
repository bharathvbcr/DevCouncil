package devmap

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

const accessStatus = `{"host_contract_version":1,"schema_version":19,"expected_schema_version":19,"schema_relation":"current","reader_ready":true,"query_ready":true,"db_path":"db","generation_id":7,"is_fresh":true,"capabilities":{"explore":true,"impact":true,"trace":true,"affected":true,"access":true,"writers":true}}`

const accessValidEnvelope = `{"items":[{"source_file":"pkg/a.go","source_symbol":"pkg/a.go::Update","target_file":"pkg/state.go","target_symbol":"pkg/state.go::State.count","access_kind":"write","confidence":1.0}],"resolution":"Available","shown":1,"total":1,"hidden":0,"truncated":false,"tokens_used":24,"walk_incomplete":"","unrecorded_sites":0}`

const writersValidEnvelope = `{"items":[{"source_file":"pkg/a.go","source_symbol":"pkg/a.go::Update","target_file":"pkg/state.go","target_symbol":"pkg/state.go::State.count","access_kind":"write","confidence":1.0}],"resolution":"Available","shown":1,"total":1,"hidden":0,"truncated":false,"tokens_used":24,"walk_incomplete":"","unrecorded_sites":0}`

func recordingAccessDevmap(t *testing.T, status, accessResp, writersResp string) (*Client, string) {
	t.Helper()
	dir := t.TempDir()
	argsLog := filepath.Join(dir, "args")
	script := "#!/bin/sh\n" +
		"printf '%s\\n' \"$*\" >> '" + argsLog + "'\n" +
		"case \" $* \" in\n" +
		"  *\" access --help \"*) echo 'usage: devmap access --budget <N> --depth <D> -- <TARGET>'; exit 0;;\n" +
		"  *\" manifest --help \"*) echo 'usage: devmap manifest --graph-output <PATH>'; exit 0;;\n" +
		"  *\" status \"*) cat <<'EOF'\n" + status + "\nEOF\n;;\n" +
		"  *\" access \"*) cat <<'EOF'\n" + accessResp + "\nEOF\n;;\n" +
		"  *\" writers \"*) cat <<'EOF'\n" + writersResp + "\nEOF\n;;\n" +
		"esac\n"
	path := filepath.Join(dir, "devmap")
	writeFakeBinary(t, path, script)
	return New(path, dir), argsLog
}

func TestAccessAndWritersAdvancedQueries(t *testing.T) {
	c, argsLog := recordingAccessDevmap(t, accessStatus, accessValidEnvelope, writersValidEnvelope)

	res, err := c.Advanced(context.Background(), AdvancedQuery{
		Kind:   QueryAccess,
		Query:  "pkg/a.go::Update",
		Depth:  2,
		Budget: 500,
	})
	if err != nil {
		t.Fatalf("QueryAccess failed: %v", err)
	}
	env, err := DecodeAccessEnvelope(res.Data)
	if err != nil {
		t.Fatalf("DecodeAccessEnvelope(access): %v", err)
	}
	if !env.Complete() || len(env.Items) != 1 || !env.Items[0].AccessKind.IsMutating() || env.Items[0].AccessKind.IsVerifiedReadOnly() {
		t.Fatalf("unexpected decoded access envelope: %+v", env)
	}

	wRes, err := c.Advanced(context.Background(), AdvancedQuery{
		Kind:    QueryWriters,
		Query:   "-state.count",
		Depth:   3,
		Budget:  600,
		MinRung: "deterministic",
	})
	if err != nil {
		t.Fatalf("QueryWriters failed: %v", err)
	}
	wEnv, err := DecodeAccessEnvelope(wRes.Data)
	if err != nil {
		t.Fatalf("DecodeAccessEnvelope(writers): %v", err)
	}
	if wEnv.UnrecordedSites != 0 || wEnv.Truncated || wEnv.WalkIncomplete != "" {
		t.Fatalf("unexpected writers envelope: %+v", wEnv)
	}

	raw, err := os.ReadFile(argsLog)
	if err != nil {
		t.Fatal(err)
	}
	logText := string(raw)
	if !strings.Contains(logText, "access --budget 500 --depth 2 -- pkg/a.go::Update") {
		t.Errorf("access invocation missing expected args:\n%s", logText)
	}
	if !strings.Contains(logText, "writers --budget 600 --depth 3 --min-rung deterministic -- -state.count") {
		t.Errorf("writers invocation missing expected args:\n%s", logText)
	}
}

func TestValidateAdvancedQueryAccessAndWritersBounds(t *testing.T) {
	for _, q := range []AdvancedQuery{
		{Kind: QueryAccess, Query: "", Depth: 2, Budget: 100},
		{Kind: QueryAccess, Query: "   ", Depth: 2, Budget: 100},
		{Kind: QueryAccess, Query: "Foo", Depth: 0, Budget: 100},
		{Kind: QueryWriters, Query: "", Depth: 2, Budget: 100},
		{Kind: QueryWriters, Query: "Foo", Depth: 65, Budget: 100},
		{Kind: QueryWriters, Query: strings.Repeat("x", 4097), Depth: 2, Budget: 100},
	} {
		if err := ValidateAdvancedQuery(q); err == nil {
			t.Errorf("expected ValidateAdvancedQuery to reject %+v", q)
		}
	}
}

func TestAccessEnvelopeRejectsMissingCompletenessAccounting(t *testing.T) {
	cases := map[string]string{
		"missing truncated":        strings.Replace(accessValidEnvelope, `,"truncated":false`, "", 1),
		"missing walk_incomplete":  strings.Replace(accessValidEnvelope, `,"walk_incomplete":""`, "", 1),
		"null walk_incomplete":     strings.Replace(accessValidEnvelope, `"walk_incomplete":""`, `"walk_incomplete":null`, 1),
		"missing unrecorded_sites": strings.Replace(accessValidEnvelope, `,"unrecorded_sites":0`, "", 1),
		"negative unrecorded":      strings.Replace(accessValidEnvelope, `"unrecorded_sites":0`, `"unrecorded_sites":-1`, 1),
		"float unrecorded":         strings.Replace(accessValidEnvelope, `"unrecorded_sites":0`, `"unrecorded_sites":1.5`, 1),
	}
	for name, body := range cases {
		t.Run(name, func(t *testing.T) {
			c, _ := recordingAccessDevmap(t, accessStatus, body, body)
			if _, err := c.Advanced(context.Background(), AdvancedQuery{Kind: QueryAccess, Query: "Foo", Depth: 2, Budget: 100}); err == nil {
				t.Errorf("QueryAccess accepted invalid envelope (%s)", name)
			}
			if _, err := c.Advanced(context.Background(), AdvancedQuery{Kind: QueryWriters, Query: "Foo", Depth: 2, Budget: 100}); err == nil {
				t.Errorf("QueryWriters accepted invalid envelope (%s)", name)
			}
		})
	}
}

func TestUnrecordedStrictlyDistinctFromReadOnly(t *testing.T) {
	if AccessUnrecorded.IsVerifiedReadOnly() {
		t.Fatal("AccessUnrecorded must never be classified as read-only")
	}
	if AccessKind("").IsVerifiedReadOnly() {
		t.Fatal("empty AccessKind must never be classified as read-only")
	}
	if !AccessReadOnly.IsVerifiedReadOnly() || AccessReadOnly.IsMutating() {
		t.Fatal("AccessReadOnly classification mismatch")
	}
	if !AccessWrite.IsMutating() || !AccessReadWrite.IsMutating() {
		t.Fatal("write/read_write must be classified as mutating")
	}

	raw := json.RawMessage(`{"items":[{"source_file":"a.go","source_symbol":"a.go::F","access_kind":"unrecorded"}],"resolution":"Available","shown":1,"total":1,"hidden":0,"truncated":false,"tokens_used":10,"walk_incomplete":"","unrecorded_sites":0}`)
	env, err := DecodeAccessEnvelope(raw)
	if err != nil {
		t.Fatalf("DecodeAccessEnvelope: %v", err)
	}
	if env.Complete() {
		t.Fatal("envelope with unrecorded item must not be Complete() even when unrecorded_sites == 0")
	}

	unknownRaw := json.RawMessage(`{"items":[{"source_file":"a.go","source_symbol":"a.go::F","access_kind":"mystery_access"}],"resolution":"Available","shown":1,"total":1,"hidden":0,"truncated":false,"tokens_used":10,"walk_incomplete":"","unrecorded_sites":0}`)
	if _, err := DecodeAccessEnvelope(unknownRaw); err == nil {
		t.Fatal("DecodeAccessEnvelope must reject unrecognized access_kind")
	}
	if (AccessEnvelope{
		Items:      []AccessItem{{SourceSymbol: "a.go::F", AccessKind: AccessKind("mystery_access")}},
		Resolution: json.RawMessage(`"Available"`),
	}).Complete() {
		t.Fatal("Complete() must return false for unrecognized access_kind")
	}

	unresolvedRaw := json.RawMessage(`{"items":[],"resolution":"NotFound","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":10,"walk_incomplete":"","unrecorded_sites":0}`)
	unresolvedEnv, err := DecodeAccessEnvelope(unresolvedRaw)
	if err != nil {
		t.Fatalf("DecodeAccessEnvelope(unresolved): %v", err)
	}
	if unresolvedEnv.ResolutionAvailable() || unresolvedEnv.Complete() {
		t.Fatal("envelope with non-Available resolution must not be Complete()")
	}
}

func TestProbeAccessProvenanceCachesAndDegradesOnOlderBinary(t *testing.T) {
	t.Run("supported_cached", func(t *testing.T) {
		dir := t.TempDir()
		bin, log := countingDevmap(t, dir, "usage: devmap access [OPTIONS]\n  --budget <N>\n  --depth <D>")
		c := New(bin, dir)

		for i := 0; i < 3; i++ {
			ok, err := c.ProbeAccessProvenance(context.Background())
			if err != nil || !ok {
				t.Fatalf("probe %d = (%t, %v), want (true, nil)", i, ok, err)
			}
		}
		if runs := argvCount(t, log); runs != 1 {
			t.Fatalf("expected 1 cached probe execution, got %d", runs)
		}
	})

	t.Run("older_binary_unsupported_without_error", func(t *testing.T) {
		dir := t.TempDir()
		bin := writeBinary(t, dir, "devmap",
			"#!/bin/sh\ncase \" $* \" in\n  *\" access --help \"*) echo 'error: unrecognized subcommand access' >&2; exit 2;;\n  *\" manifest --help \"*) echo '--graph-output'; exit 0;;\nesac\necho '{}'\n")
		c := New(bin, dir)

		ok, err := c.ProbeAccessProvenance(context.Background())
		if err != nil {
			t.Fatalf("older binary probe returned error %v, want nil error with supported=false", err)
		}
		if ok {
			t.Fatal("older binary without access subcommand must report supported=false")
		}
		// WarmSession shares parent's cached probe verdict.
		warm := c.WarmSession()
		ok2, err2 := warm.ProbeAccessProvenance(context.Background())
		if err2 != nil || ok2 {
			t.Fatalf("warm session probe = (%t, %v), want (false, nil)", ok2, err2)
		}
	})
}
