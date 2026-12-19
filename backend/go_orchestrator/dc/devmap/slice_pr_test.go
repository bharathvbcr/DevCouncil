package devmap

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

const sliceTestHead = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
const sliceOtherHead = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

func sliceDoc(headSHA string, budget, tokensUsed, shown, total, hidden int, truncated bool) string {
	return fmt.Sprintf(`{
  "change": "HEAD~1..%s",
  "head_sha": %q,
  "budget": %d,
  "depth": 3,
  "max_hunks": 64,
  "resolution": "indexed",
  "shown": %d,
  "total": %d,
  "hidden": %d,
  "truncated": %t,
  "tokens_used": %d,
  "complete": %t,
  "hunks": [{"file_path": "src/lib.rs", "old_start": 1, "old_lines": 1, "new_start": 1, "new_lines": 1, "deletion_only": false, "header": "@@ -1 +1 @@", "patch": "@@ -1 +1 @@\n-old\n+new", "tokens": 20}],
  "symbols": [{"qualified_name": "src/lib.rs::target", "file_path": "src/lib.rs", "start_line": 1, "end_line": 3, "changed_lines": 1, "deletion_only": false, "body": "fn target() {}", "tokens": 20}],
  "callers": [],
  "callees": [],
  "unattributed": [],
  "unavailable": []
}`, headSHA, headSHA, budget, shown, total, hidden, truncated, tokensUsed, !truncated)
}

func TestDecodeSlicePRValid(t *testing.T) {
	raw := sliceDoc(sliceTestHead, 8000, 40, 2, 3, 1, true)
	res, err := DecodeSlicePR([]byte(raw))
	if err != nil {
		t.Fatalf("DecodeSlicePR failed: %v", err)
	}
	if res.HeadSHA != sliceTestHead || res.Head() != sliceTestHead {
		t.Errorf("head mismatch: head_sha=%q head()=%q", res.HeadSHA, res.Head())
	}
	if res.Shown != 2 || res.Hidden != 1 || res.Total != 3 || !res.Truncated || res.TokensUsed != 40 {
		t.Errorf("unexpected counts: %+v", res)
	}
}

func TestDecodeSlicePRDecodesNonSymbolKind(t *testing.T) {
	raw := strings.Replace(
		sliceDoc(sliceTestHead, 8000, 40, 2, 2, 0, false),
		`"unattributed": []`,
		`"unattributed": [{"path": "src/lib.rs", "reason": {"kind": "outside_every_symbol", "nearest_symbol": "src/lib.rs::target", "non_symbol_kind": "comment"}}]`,
		1,
	)
	res, err := DecodeSlicePR([]byte(raw))
	if err != nil {
		t.Fatalf("DecodeSlicePR failed: %v", err)
	}
	if len(res.Unattributed) != 1 || res.Unattributed[0].NonSymbolKind != "comment" {
		t.Fatalf("unattributed = %+v, want NonSymbolKind=comment", res.Unattributed)
	}
}

func TestDecodeSlicePRRejectsMissingCompletenessFields(t *testing.T) {
	for _, field := range []string{
		"change", "head_sha", "budget", "resolution", "shown", "total", "hidden",
		"truncated", "tokens_used", "complete", "hunks", "symbols", "callers",
		"callees", "unattributed", "unavailable",
	} {
		raw := sliceDoc(sliceTestHead, 8000, 40, 2, 2, 0, false)
		mutated := strings.Replace(raw, `"`+field+`":`, `"x_`+field+`":`, 1)
		if _, err := DecodeSlicePR([]byte(mutated)); err == nil {
			t.Errorf("expected DecodeSlicePR to reject missing field %q", field)
		}
	}
}

func TestDecodeSlicePRRejectsImpossibleCountsAndBudgetOverflow(t *testing.T) {
	cases := []struct {
		name string
		raw  string
	}{
		{"tokens_exceed_budget", sliceDoc(sliceTestHead, 30, 40, 2, 2, 0, false)},
		{"shown_plus_hidden_mismatch", sliceDoc(sliceTestHead, 8000, 40, 2, 5, 1, true)},
		{"shown_disagrees_with_carried", sliceDoc(sliceTestHead, 8000, 40, 1, 2, 1, true)},
		{"truncated_flag_inconsistent", sliceDoc(sliceTestHead, 8000, 40, 2, 3, 1, false)},
		{"invalid_head_sha", sliceDoc("not-a-sha", 8000, 40, 2, 2, 0, false)},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := DecodeSlicePR([]byte(tc.raw)); err == nil {
				t.Errorf("expected error for case %s", tc.name)
			}
		})
	}
}

func TestDecodeSlicePRRejectsOversizedPayload(t *testing.T) {
	huge := make([]byte, maxSlicePRBytes+1)
	for i := range huge {
		huge[i] = ' '
	}
	if _, err := DecodeSlicePR(huge); err == nil {
		t.Fatal("expected DecodeSlicePR to reject payload exceeding maxSlicePRBytes")
	}
}

func writeFakeSliceDevmap(t *testing.T, scriptBody string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "devmap")
	if err := os.WriteFile(bin, []byte("#!/bin/sh\n"+scriptBody+"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

func TestClientSlicePRRejectsHeadMismatchCapabilityAndGenerationDrift(t *testing.T) {
	statusJSON := func(gen int, capSlice bool) string {
		return fmt.Sprintf(`{"db_path":"/tmp/devmap.sqlite","generation_id":%d,"host_contract_version":%d,"schema_relation":"current","reader_ready":true,"query_ready":true,"capabilities":{"slice_pr":%t}}`, gen, HostContractVersion, capSlice)
	}
	validSlice := sliceDoc(sliceTestHead, 8000, 40, 2, 2, 0, false)

	t.Run("succeeds_on_matching_head_and_stable_generation", func(t *testing.T) {
		bin := writeFakeSliceDevmap(t, fmt.Sprintf(`
case "$*" in
  *status*) printf '%%s\n' '%s' ;;
  *slice-pr*) printf '%%s\n' '%s' ;;
esac`, statusJSON(7, true), strings.ReplaceAll(validSlice, "\n", " ")))
		c := New(bin, t.TempDir())
		res, err := c.SlicePR(context.Background(), SlicePROptions{
			Since:           "HEAD~1",
			ExpectedHeadSHA: sliceTestHead,
			Budget:          8000,
		})
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if res.Index == nil || res.Index.GenerationID != 7 {
			t.Fatalf("expected index generation 7, got %+v", res.Index)
		}
	})

	t.Run("rejects_mismatched_head_sha", func(t *testing.T) {
		bin := writeFakeSliceDevmap(t, fmt.Sprintf(`
case "$*" in
  *status*) printf '%%s\n' '%s' ;;
  *slice-pr*) printf '%%s\n' '%s' ;;
esac`, statusJSON(7, true), strings.ReplaceAll(validSlice, "\n", " ")))
		c := New(bin, t.TempDir())
		_, err := c.SlicePR(context.Background(), SlicePROptions{
			Since:           "HEAD~1",
			ExpectedHeadSHA: sliceOtherHead,
			Budget:          8000,
		})
		if err == nil || !strings.Contains(err.Error(), "head_sha mismatch") {
			t.Fatalf("expected head_sha mismatch error, got %v", err)
		}
	})

	t.Run("rejects_missing_slice_pr_capability", func(t *testing.T) {
		bin := writeFakeSliceDevmap(t, fmt.Sprintf(`
case "$*" in
  *status*) printf '%%s\n' '%s' ;;
esac`, statusJSON(7, false)))
		c := New(bin, t.TempDir())
		_, err := c.SlicePR(context.Background(), SlicePROptions{
			Since:  "HEAD~1",
			Budget: 8000,
		})
		if err == nil || !strings.Contains(err.Error(), `capability "slice_pr"`) {
			t.Fatalf("expected missing capability error, got %v", err)
		}
	})

	t.Run("rejects_generation_id_drift", func(t *testing.T) {
		counterFile := filepath.Join(t.TempDir(), "count")
		bin := writeFakeSliceDevmap(t, fmt.Sprintf(`
case "$*" in
  *status*)
    if [ ! -f %q ]; then
      echo 1 > %q
      printf '%%s\n' '%s'
    else
      printf '%%s\n' '%s'
    fi
    ;;
  *slice-pr*) printf '%%s\n' '%s' ;;
esac`, counterFile, counterFile, statusJSON(7, true), statusJSON(8, true), strings.ReplaceAll(validSlice, "\n", " ")))
		c := New(bin, t.TempDir())
		_, err := c.SlicePR(context.Background(), SlicePROptions{
			Since:           "HEAD~1",
			ExpectedHeadSHA: sliceTestHead,
			Budget:          8000,
		})
		if err == nil || !strings.Contains(err.Error(), "devmap index changed during slice_pr") {
			t.Fatalf("expected generation drift error, got %v", err)
		}
	})

	t.Run("rejects_generation_id_drift_even_inside_WithCall", func(t *testing.T) {
		counterFile := filepath.Join(t.TempDir(), "count-call")
		bin := writeFakeSliceDevmap(t, fmt.Sprintf(`
case "$*" in
  *status*)
    if [ ! -f %q ]; then
      echo 1 > %q
      printf '%%s\n' '%s'
    else
      printf '%%s\n' '%s'
    fi
    ;;
  *slice-pr*) printf '%%s\n' '%s' ;;
esac`, counterFile, counterFile, statusJSON(7, true), statusJSON(8, true), strings.ReplaceAll(validSlice, "\n", " ")))
		c := New(bin, t.TempDir())
		_, err := c.SlicePR(WithCall(context.Background()), SlicePROptions{
			Since:           "HEAD~1",
			ExpectedHeadSHA: sliceTestHead,
			Budget:          8000,
		})
		if err == nil || !strings.Contains(err.Error(), "devmap index changed during slice_pr") {
			t.Fatalf("expected generation drift error inside WithCall, got %v", err)
		}
	})

	t.Run("respects_explicit_Env_allowlist", func(t *testing.T) {
		t.Setenv("DEVCOUNCIL_TEST_SECRET", "super-secret-value")
		leakFile := filepath.Join(t.TempDir(), "env.txt")
		bin := writeFakeSliceDevmap(t, fmt.Sprintf(`
printf '%%s' "${DEVCOUNCIL_TEST_SECRET:-}" >> %q
case "$*" in
  *status*) printf '%%s\n' '%s' ;;
  *slice-pr*) printf '%%s\n' '%s' ;;
esac`, leakFile, statusJSON(7, true), strings.ReplaceAll(validSlice, "\n", " ")))
		c := New(bin, t.TempDir())
		c.Env = []string{"PATH=" + os.Getenv("PATH")}
		if _, err := c.SlicePR(context.Background(), SlicePROptions{
			Since:           "HEAD~1",
			ExpectedHeadSHA: sliceTestHead,
			Budget:          8000,
		}); err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		leaked, err := os.ReadFile(leakFile)
		if err != nil {
			t.Fatalf("read leak file: %v", err)
		}
		if len(leaked) != 0 {
			t.Fatalf("subprocess inherited secret env var: %q", string(leaked))
		}
	})
}
