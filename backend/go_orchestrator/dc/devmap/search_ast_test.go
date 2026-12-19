package devmap

import (
	"context"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
)

func writeArgvRecordingDevmap(t *testing.T, body string) (bin, logFile string) {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell stub requires POSIX sh")
	}
	dir := t.TempDir()
	logFile = filepath.Join(dir, "argv.log")
	bin = filepath.Join(dir, "devmap")
	script := "#!/bin/sh\n" +
		"first=1\n" +
		"for a in \"$@\"; do\n" +
		"  if [ $first -eq 1 ]; then printf '%s' \"$a\" >> \"" + logFile + "\"; first=0\n" +
		"  else printf '\\t%s' \"$a\" >> \"" + logFile + "\"; fi\n" +
		"done\n" +
		"printf '\\n' >> \"" + logFile + "\"\n" +
		body + "\n"
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin, logFile
}

func readLoggedArgv(t *testing.T, logFile string) [][]string {
	t.Helper()
	data, err := os.ReadFile(logFile)
	if err != nil {
		t.Fatal(err)
	}
	raw := strings.TrimSuffix(string(data), "\n")
	if raw == "" {
		return nil
	}
	lines := strings.Split(raw, "\n")
	out := make([][]string, 0, len(lines))
	for _, l := range lines {
		out = append(out, strings.Split(l, "\t"))
	}
	return out
}

func TestSearchWithOptionsPassesPathsAndFencesQuery(t *testing.T) {
	bin, logFile := writeArgvRecordingDevmap(t, `
if [ "$2" = "search" ]; then
  printf '%s\n' '{"items":[{"file_path":"src/auth/store.go","kind":"Struct","score":1.0,"source_span":"type Store struct{}","symbol_name":"Store"}],"hidden":0}'
  exit 0
fi
if [ "$2" = "status" ]; then
  printf '%s\n' '{"generation_id":1,"node_count":1,"is_fresh":true}'
  exit 0
fi
exit 2
`)
	client := New(bin, t.TempDir())
	res, err := client.SearchWithOptions(context.Background(), "-dash", SearchOptions{
		Paths: []string{"src/auth", "pkg/core"},
	})
	if err != nil {
		t.Fatalf("SearchWithOptions error: %v", err)
	}
	if len(res.Items) != 1 || res.Items[0].Name != "Store" {
		t.Fatalf("unexpected items: %+v", res.Items)
	}
	invocations := readLoggedArgv(t, logFile)
	want := []string{"--json", "search", "--budget", "2000", "--path", "src/auth", "--path", "pkg/core", "--", "-dash"}
	if len(invocations) < 1 || !reflect.DeepEqual(invocations[0], want) {
		t.Fatalf("argv = %v, want %v", invocations, want)
	}
}

func TestAstPassesLimitPathsAndFencesQuery(t *testing.T) {
	bin, logFile := writeArgvRecordingDevmap(t, `
if [ "$2" = "ast" ]; then
  printf '%s\n' '{"matches":[{"path":"src/a.go","language":"go","kind":"Function","name":"Parse","qualified_name":"Parse","span_start":10,"span_end":50,"exported":true,"engine":"TreeSitter","parse_outcome":"Parsed"}],"shown":1,"total":4,"hidden":3,"truncated":true,"corpus_symbols":20}'
  exit 0
fi
exit 2
`)
	client := New(bin, t.TempDir())
	res, err := client.Ast(context.Background(), "-weird", AstOptions{
		Paths: []string{"src"},
		Limit: 25,
	})
	if err != nil {
		t.Fatalf("Ast error: %v", err)
	}
	if res.Total != 4 || res.Shown != 1 || !res.Truncated || len(res.Matches) != 1 {
		t.Fatalf("unexpected AstResult: %+v", res)
	}
	if res.Matches[0].SpanStart != 10 || res.Matches[0].SpanEnd != 50 {
		t.Fatalf("unexpected span: %+v", res.Matches[0])
	}
	invocations := readLoggedArgv(t, logFile)
	want := []string{"--json", "ast", "--limit", "25", "--path", "src", "--", "-weird"}
	if len(invocations) != 1 || !reflect.DeepEqual(invocations[0], want) {
		t.Fatalf("argv = %v, want %v", invocations, want)
	}
}

func TestAstWrapsUnsupportedPathFlagError(t *testing.T) {
	bin, _ := writeArgvRecordingDevmap(t, `
printf "error: unexpected argument '--path' found\n" >&2
exit 2
`)
	client := New(bin, t.TempDir())
	_, err := client.Ast(context.Background(), "Parse", AstOptions{
		Paths: []string{"src"},
		Limit: 10,
	})
	if err == nil {
		t.Fatal("expected error for unsupported --path flag")
	}
	if !strings.Contains(err.Error(), "does not support `--path` on `devmap ast`") {
		t.Fatalf("expected remediation message, got: %v", err)
	}
}

func TestDeadWithOptionsPassesPathsAndDecodesExcluded(t *testing.T) {
	bin, logFile := writeArgvRecordingDevmap(t, `
if [ "$2" = "dead" ]; then
  printf '%s\n' '{"items":[{"file_path":"src/auth/unused.go","kind":"Function","symbol_name":"orphan","confidence":0.9,"is_exempt":false}],"hidden":0,"excluded":{"not_examined":14,"exempt":3,"languages":[]}}'
  exit 0
fi
if [ "$2" = "status" ]; then
  printf '%s\n' '{"generation_id":1,"node_count":10,"is_fresh":true}'
  exit 0
fi
exit 2
`)
	client := New(bin, t.TempDir())
	res, err := client.DeadWithOptions(context.Background(), DeadOptions{
		Paths: []string{"src/auth", "", "pkg/core"},
	})
	if err != nil {
		t.Fatalf("DeadWithOptions error: %v", err)
	}
	if len(res.Items) != 1 || res.Items[0].Name != "orphan" {
		t.Fatalf("unexpected items: %+v", res.Items)
	}
	if res.Excluded == nil || res.Excluded.NotExamined != 14 || res.Excluded.Exempt != 3 {
		t.Fatalf("unexpected excluded: %+v", res.Excluded)
	}
	invocations := readLoggedArgv(t, logFile)
	want := []string{"--json", "dead", "--budget", "2000", "--path", "src/auth", "--path", "pkg/core"}
	if len(invocations) < 1 || !reflect.DeepEqual(invocations[0], want) {
		t.Fatalf("argv = %v, want %v", invocations, want)
	}
}

func TestDeadWithOptionsWrapsUnsupportedPathFlagError(t *testing.T) {
	bin, _ := writeArgvRecordingDevmap(t, `
printf "error: unexpected argument '--path' found\n" >&2
exit 2
`)
	client := New(bin, t.TempDir())
	_, err := client.DeadWithOptions(context.Background(), DeadOptions{
		Paths: []string{"src/auth"},
	})
	if err == nil {
		t.Fatal("expected error for unsupported --path flag")
	}
	if !strings.Contains(err.Error(), "does not support `--path` on `devmap dead`") {
		t.Fatalf("expected remediation message, got: %v", err)
	}
}
