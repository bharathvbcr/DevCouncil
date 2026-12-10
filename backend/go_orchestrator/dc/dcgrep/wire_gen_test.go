package dcgrep

import (
	"context"
	"os/exec"
	"strings"
	"testing"
)

func TestWireTypesMatchSchema(t *testing.T) {
	cmd := exec.Command("go", "run", "./gen", "--check")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("generated wire_gen.go is out of sync with backend/contracts/dcgrep.schema.json:\n%s\n%v", out, err)
	}
}

func TestHealthLimitsAndCapabilitiesEnforcedAtRuntime(t *testing.T) {
	script := `#!/bin/sh
if [ "$1" = "health" ]; then
  echo '{"ok":true,"id":"dcgrep","component":"dc-grep","version":"0.2.5","searcher":"dc-grep","schema_version":1,"engine":"ripgrep","index_engine":"tgrep-core","ranked_engines":["bm25"],"ranked_vocabularies":["code-v1"],"limits":{"max_results":10,"max_list_results":25},"capabilities":{"fixed_strings":true,"include_hidden":false,"preserve_whitespace":true,"include_oversized":false,"include_symlinks":false,"precompose_unicode":true,"include_devcouncil":true,"ignore_dot_ignore":true,"include_git_tracked":true}}'
  exit 0
fi
if [ "$1" = "search" ]; then
  echo '{"ok":true,"schema_version":1,"pattern":"needle","count":0,"matches":[],"files_searched":1,"index":{"status":"scan","reason":"no index","files_indexed":0,"files_filtered":0,"files_stale":0},"skipped":{"too_large":0,"binary":0,"unreadable":0,"unrepresentable_name":0},"ignore_rules_applied":true}'
  exit 0
fi
if [ "$1" = "files" ]; then
  echo '{"ok":true,"schema_version":1,"count":0,"paths":[],"skipped":{"too_large":0,"binary":0,"unreadable":0,"unrepresentable_name":0},"ignore_rules_applied":true}'
  exit 0
fi
exit 1
`
	client := New(fake(t, "dcgrep-caps.sh", script), t.TempDir())
	ctx := context.Background()

	health, err := client.Health(ctx)
	if err != nil {
		t.Fatalf("Health failed: %v", err)
	}
	if health.Limits.MaxResults != 10 || health.Limits.MaxListResults != 25 {
		t.Fatalf("unexpected limits: %+v", health.Limits)
	}

	// Exceeding max_results limit is refused before spawning search.
	if _, err := client.Search(ctx, Request{Pattern: "needle", MaxResults: 11}); err == nil || !strings.Contains(err.Error(), "exceeds searcher limit") {
		t.Fatalf("expected max_results limit error, got %v", err)
	}

	// Unadvertised search capability is refused.
	if _, err := client.Search(ctx, Request{Pattern: "needle", IncludeHidden: true}); err == nil || !strings.Contains(err.Error(), "include_hidden") {
		t.Fatalf("expected missing capability error for include_hidden, got %v", err)
	}

	// Advertised search capability within limit succeeds and decodes Result.Index + SchemaVersion.
	res, err := client.Search(ctx, Request{Pattern: "needle", FixedStrings: true, MaxResults: 10})
	if err != nil {
		t.Fatalf("expected valid search to pass, got %v", err)
	}
	if res.SchemaVersion != SchemaVersion {
		t.Fatalf("expected schema_version %d, got %d", SchemaVersion, res.SchemaVersion)
	}
	if res.Index.Status != "scan" || res.Index.Reason != "no index" {
		t.Fatalf("expected Result.Index to decode, got %+v", res.Index)
	}

	// Exceeding max_list_results limit is refused.
	if _, err := client.List(ctx, ListRequest{MaxResults: 26}); err == nil || !strings.Contains(err.Error(), "exceeds searcher list limit") {
		t.Fatalf("expected max_list_results limit error, got %v", err)
	}

	// Unadvertised list capability is refused.
	if _, err := client.List(ctx, ListRequest{IncludeOversized: true}); err == nil || !strings.Contains(err.Error(), "include_oversized") {
		t.Fatalf("expected missing capability error for include_oversized, got %v", err)
	}

	// Valid list request succeeds.
	listRes, err := client.List(ctx, ListRequest{MaxResults: 25})
	if err != nil {
		t.Fatalf("expected valid list to pass, got %v", err)
	}
	if listRes.SchemaVersion != SchemaVersion {
		t.Fatalf("expected list schema_version %d, got %d", SchemaVersion, listRes.SchemaVersion)
	}
}

func TestResponseSchemaVersionMismatchIsRefused(t *testing.T) {
	script := `#!/bin/sh
echo '{"ok":true,"schema_version":99,"pattern":"x","count":0,"matches":[],"files_searched":0,"index":{"status":"scan","reason":null,"files_indexed":0,"files_filtered":0,"files_stale":0},"skipped":{"too_large":0,"binary":0,"unreadable":0,"unrepresentable_name":0},"ignore_rules_applied":true}'
`
	client := New(fake(t, "dcgrep-bad-schema.sh", script), t.TempDir())
	if _, err := client.Search(context.Background(), Request{Pattern: "x"}); err == nil || !strings.Contains(err.Error(), "schema 99") {
		t.Fatalf("expected schema_version mismatch error, got %v", err)
	}
}

func TestRankedResultDecodesIndexPostings(t *testing.T) {
	script := `#!/bin/sh
echo '{"ok":true,"schema_version":1,"query":"hello","count":0,"files":[],"vocabulary":"code-v1","files_indexed":3,"files_seen":3,"complete":true,"lexical_limit_reason":null,"walk_errors":0,"lexical_unindexed":0,"index_postings":42,"terms_unknown":0,"terms_total":1,"stale_files":0}'
`
	client := New(fake(t, "dcgrep-rank.sh", script), t.TempDir())
	res, err := client.Rank(context.Background(), RankedRequest{Query: "hello"})
	if err != nil {
		t.Fatalf("Rank failed: %v", err)
	}
	if res.IndexPostings != 42 {
		t.Fatalf("expected IndexPostings=42, got %d", res.IndexPostings)
	}
	if res.SchemaVersion != SchemaVersion {
		t.Fatalf("expected SchemaVersion=%d, got %d", SchemaVersion, res.SchemaVersion)
	}
}
