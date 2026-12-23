package devmap

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The structural verifier and the PR gate block on what `dead`, `clones` and
// `diagnostics` report. devmap can hide findings a repository waives (an
// inline `devmap: allow(...)` comment, a rule in `.devmap/suppressions.toml`),
// and both are written by the change under review, so devmap only does it when
// asked: with `--apply-suppressions`, `--suppressions`, `--include-suppressed`
// or `--audit-suppressions`. This test holds the other half of that contract.
// The client never asks, on any of the three commands, with or without the
// options a gate passes. A change that starts passing one of those flags here
// lets a pull request waive its own blockers, and has to delete this test to
// do it.
func TestBlockingQueriesNeverAskDevmapToSuppressFindings(t *testing.T) {
	dir := t.TempDir()
	log := filepath.Join(dir, "argv.log")
	script := `#!/bin/sh
case " $* " in *" --help "*) echo 'usage: devmap'; exit 0;; esac
printf '%s\n' "$*" >> "` + log + `"
for a in "$@"; do
  case "$a" in
    status)
      echo '{"db_path":"x","generation_id":3,"node_count":100,"edge_count":50,"pending_count":0,"quarantined_count":0,"is_fresh":true,"degraded_reason":null}'
      exit 0;;
    dead)
      echo '{"resolution":"Resolved","items":[],"shown":0,"hidden":0,"total":0,"truncated":false}'
      exit 0;;
    clones)
      echo '{"groups":{"items":[],"hidden":0,"shown":0,"total":0,"truncated":false},"signed_symbols":10,"unsigned_symbols":0}'
      exit 0;;
    diagnostics)
      echo '{"schema_version":1,"resolution":"Resolved","generation_id":3,"dead":{"resolution":"Resolved","items":[],"shown":0,"hidden":0,"total":0,"truncated":false},"unwired":{"paths":[],"total":0},"clones":{"groups":{"items":[],"hidden":0,"shown":0,"total":0,"truncated":false},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{}}'
      exit 0;;
  esac
done
exit 0
`
	bin := filepath.Join(dir, "devmap")
	writeFakeBinary(t, bin, script)
	c := New(bin, dir)
	ctx := context.Background()

	if _, err := c.Dead(ctx); err != nil {
		t.Fatalf("Dead: %v", err)
	}
	if _, err := c.DeadWithOptions(ctx, DeadOptions{Paths: []string{"pkg/a.go", "pkg/b"}}); err != nil {
		t.Fatalf("DeadWithOptions: %v", err)
	}
	if _, err := c.Clones(ctx, ClonesOptions{}); err != nil {
		t.Fatalf("Clones: %v", err)
	}
	if _, err := c.Clones(ctx, ClonesOptions{Kind: "exact", MinNodes: 40, Path: "pkg/a.go"}); err != nil {
		t.Fatalf("Clones with options: %v", err)
	}
	if _, err := c.Diagnostics(ctx, DiagnosticsOptions{}); err != nil {
		t.Fatalf("Diagnostics: %v", err)
	}
	if _, err := c.Diagnostics(ctx, DiagnosticsOptions{Paths: []string{"pkg/a.go"}, NoChurn: true}); err != nil {
		t.Fatalf("Diagnostics with options: %v", err)
	}
	for _, kind := range []QueryKind{QueryClones, QueryDiagnostics} {
		args, _ := advancedCLIArgs(AdvancedQuery{Kind: kind, Budget: 2000, File: "pkg/a.go", Targets: []string{"pkg/a.go"}}, 2000)
		if len(args) == 0 {
			t.Fatalf("advancedCLIArgs(%s) built no argv", kind)
		}
		if joined := strings.Join(args, " "); strings.Contains(joined, "suppress") {
			t.Fatalf("advanced %s query asks devmap to suppress findings: %q", kind, joined)
		}
	}

	raw, err := os.ReadFile(log)
	if err != nil {
		t.Fatalf("the fake devmap recorded no invocation: %v", err)
	}
	seen := map[string]int{}
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if strings.Contains(line, "suppress") {
			t.Fatalf("a blocking query asked devmap to suppress findings: %q", line)
		}
		for _, command := range []string{"dead", "clones", "diagnostics"} {
			if strings.Contains(" "+line+" ", " "+command+" ") {
				seen[command]++
			}
		}
	}
	for _, command := range []string{"dead", "clones", "diagnostics"} {
		if seen[command] != 2 {
			t.Fatalf("expected two %s invocations in the log, saw %d:\n%s", command, seen[command], raw)
		}
	}
}

// The warm path translates a CLI argv into an MCP tool call, and refuses any
// argv it does not recognise rather than guess. A suppression flag is one it
// does not recognise: no warm session can be made to ask for suppression by
// smuggling the flag through a query the CLI path would have run unfiltered.
func TestWarmTranslationSendsNoSuppressionArgument(t *testing.T) {
	c := New("devmap", t.TempDir())
	for _, argv := range [][]string{
		{"dead", "--budget", "2000"},
		{"clones", "--budget", "2000", "--path", "pkg/a.go"},
		{"diagnostics", "--budget", "4000", "--path", "pkg/a.go", "--no-churn"},
	} {
		tool, args, ok := c.mapWarmToolArgs(context.Background(), nil, argv)
		if !ok {
			t.Fatalf("warm translation refused a shape the client sends: %q", argv)
		}
		for key := range args {
			if strings.Contains(key, "suppress") {
				t.Fatalf("warm %s call for %q carries %q", tool, argv, key)
			}
		}
	}
	for _, argv := range [][]string{
		{"dead", "--budget", "2000", "--apply-suppressions"},
		{"dead", "--budget", "2000", "--suppressions", "allow.toml"},
		{"clones", "--budget", "2000", "--include-suppressed"},
		{"diagnostics", "--budget", "4000", "--audit-suppressions"},
	} {
		if tool, args, ok := c.mapWarmToolArgs(context.Background(), nil, argv); ok {
			t.Fatalf("warm translation accepted %q as %s %v", argv, tool, args)
		}
	}
}
