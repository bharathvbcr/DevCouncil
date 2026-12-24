package devmap

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

// realTruncationMarker is copied verbatim from `devmap --json blast` for a
// 526-file change (443,705 bytes) under the CLI's default 256 KiB budget. The rest of that 260 KB answer is not needed here: what the
// decoder must read is this object and the top-level `truncated` flag beside it.
const realTruncationMarker = `"truncated": true,
  "result_truncation": {"arrays":[{"kept":1,"pointer":"/changed_files","total":526},{"kept":206,"pointer":"/seeds","total":256}],"arrays_total":2,"budget_bytes":262144,"original_bytes":443705,"retry_guidance":"Narrow the request using ` + "`--depth`, `--max-json-bytes`" + `."}`

// withMarker splices marker into a blastDoc as extra top-level keys.
func withMarker(doc, marker string) string {
	return strings.Replace(doc, "{\n", "{\n  "+marker+",\n", 1)
}

func TestBlastRecordsTheProducersByteBudgetCut(t *testing.T) {
	b, err := DecodeBlast([]byte(withMarker(blastDoc(limitIncomplete, "[]"), realTruncationMarker)))
	if err != nil {
		t.Fatal(err)
	}
	tr := b.Truncation
	if tr == nil {
		t.Fatal("a blast carrying result_truncation decoded as uncut")
	}
	if tr.BudgetBytes != 262144 || tr.OriginalBytes != 443705 || tr.ArraysTotal != 2 || len(tr.Arrays) != 2 {
		t.Fatalf("truncation = %+v", tr)
	}
	if got := tr.Arrays[0]; got.Pointer != "/changed_files" || got.Kept != 1 || got.Total != 526 {
		t.Errorf("arrays[0] = %+v", got)
	}
	if !tr.Cut("/changed_files") || !tr.Cut("/seeds") {
		t.Error("a listed cut list must read as cut")
	}
	if tr.Cut("/tests") || tr.Cut("/impacted") {
		t.Error("a list the complete marker does not name was not cut")
	}
}

func TestBlastWithoutAMarkerIsNotCut(t *testing.T) {
	b, err := DecodeBlast([]byte(blastDoc(limitIncomplete, "[]")))
	if err != nil {
		t.Fatal(err)
	}
	if b.Truncation != nil {
		t.Fatalf("an uncut blast reported a cut: %+v", b.Truncation)
	}
	var nilCut *BlastTruncation
	if nilCut.Cut("/changed_files") {
		t.Error("nil truncation reported a cut")
	}
}

// A marker that names fewer lists than it says were cut (devmap describes at
// most 64 one by one), or a bare `truncated: true` with no marker at all, cannot
// prove any list whole.
func TestAnIncompleteCutMarkerLeavesEveryListSuspect(t *testing.T) {
	for name, marker := range map[string]string{
		"marker capped": `"result_truncation": {"arrays":[{"kept":1,"pointer":"/seeds","total":9}],"arrays_total":70,"budget_bytes":10,"original_bytes":20}`,
		"flag only":     `"truncated": true`,
	} {
		b, err := DecodeBlast([]byte(withMarker(blastDoc(limitIncomplete, "[]"), marker)))
		if err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		if b.Truncation == nil || !b.Truncation.Cut("/changed_files") || !b.Truncation.Cut("/tests") {
			t.Errorf("%s: truncation %+v must leave every list suspect", name, b.Truncation)
		}
	}
}

// A marker this reader cannot read is refused rather than ignored: ignoring it
// is the defect: an answer cut to fit read as a whole one.
func TestAnUnreadableCutMarkerIsRefused(t *testing.T) {
	for name, marker := range map[string]string{
		"not an object":   `"result_truncation": "yes"`,
		"null":            `"result_truncation": null`,
		"no budget":       `"result_truncation": {"arrays":[],"arrays_total":0,"original_bytes":20}`,
		"pointerless row": `"result_truncation": {"arrays":[{"kept":1,"total":2}],"arrays_total":1,"budget_bytes":10,"original_bytes":20}`,
		"undercounted":    `"result_truncation": {"arrays":[{"kept":1,"pointer":"/seeds","total":2}],"arrays_total":0,"budget_bytes":10,"original_bytes":20}`,
		"kept over total": `"result_truncation": {"arrays":[{"kept":3,"pointer":"/seeds","total":2}],"arrays_total":1,"budget_bytes":10,"original_bytes":20}`,
		"truncated text":  `"truncated": "yes"`,
	} {
		if b, err := DecodeBlast([]byte(withMarker(blastDoc(limitIncomplete, "[]"), marker))); err == nil {
			t.Errorf("%s: accepted, truncation %+v", name, b.Truncation)
		}
	}
}

// Client.Blast asks devmap for a byte budget its own reader can hold, so a
// real answer is not cut at the CLI's 256 KiB default. The flag is global in
// devmap's clap surface, so it is accepted after the subcommand, which keeps
// args[0] the subcommand name in this package's error messages.
func TestClientBlastAsksForABudgetItsReaderCanHold(t *testing.T) {
	c, argv := recording(t, map[string]string{"blast": blastDoc(limitIncomplete, "[]")})
	if _, err := c.Blast(context.Background(), "origin/main"); err != nil {
		t.Fatal(err)
	}
	call := find(t, invocations(t, argv), "blast")
	want := []string{"--json", "blast", "--since", "origin/main", "--max-json-bytes=" + strconv.Itoa(blastJSONBudget)}
	if strings.Join(call, " ") != strings.Join(want, " ") {
		t.Fatalf("argv %q, want %q", call, want)
	}
	if blastJSONBudget <= 256<<10 || blastJSONBudget+1 > maxBlastBytes {
		t.Fatalf("budget %d must exceed the CLI default and, with its newline, fit the %d-byte reader", blastJSONBudget, maxBlastBytes)
	}
}

// A devmap that predates the flag refuses it; the call fails, naming why,
// rather than retrying into an answer cut at the old default.
func TestClientBlastFailsOnADevmapThatPredatesTheBudgetFlag(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "devmap")
	writeFakeBinary(t, path, "#!/bin/sh\necho \"error: unexpected argument '--max-json-bytes' found\" >&2\nexit 2\n")
	_, err := New(path, dir).Blast(context.Background(), "origin/main")
	if err == nil || !strings.Contains(err.Error(), "predates --max-json-bytes") {
		t.Fatalf("err = %v", err)
	}
}

// The cut is a hard failure in the one classification every caller shares, and
// lists cut out from under its cross-checks are not reported as the producer
// contradicting itself.
func TestACutBlastClassifiesAsAHardFailure(t *testing.T) {
	cut := func(pointer string) *BlastTruncation {
		return &BlastTruncation{BudgetBytes: 10, OriginalBytes: 20, ArraysTotal: 1,
			Arrays: []BlastTruncatedArray{{Pointer: pointer, Kept: 0, Total: 3}}}
	}
	for name, b := range map[string]*Blast{
		"complete otherwise": {Complete: true, Truncation: cut("/impacted")},
		"unattributed cut":   {Unavailable: []BlastUnavailable{{Kind: "change_unattributed"}}, Truncation: cut("/unattributed")},
		"unavailable cut":    {Truncation: cut("/unavailable")},
	} {
		cls := b.ClassifyCompleteness()
		if cls.UnattributedMismatch || len(cls.Signals) != 1 ||
			cls.Signals[0].Class != BlastSignalHardFailure || cls.Signals[0].Kind != BlastSignalKindResultTruncated {
			t.Errorf("%s: classification %+v", name, cls)
		}
		env := CompletenessEnvelopeFromBlast(b)
		if env.Complete || !env.Truncated || !env.IsWalkIncomplete() || strings.Join(env.DegradedReasons, ",") != "blast_result_truncated" {
			t.Errorf("%s: envelope %+v", name, env)
		}
	}
	// A cut elsewhere leaves the producer's own contradiction visible.
	b := &Blast{Unavailable: []BlastUnavailable{{Kind: "change_unattributed"}}, Truncation: cut("/impacted")}
	if !b.ClassifyCompleteness().UnattributedMismatch {
		t.Error("a cut impacted list hid a change_unattributed mismatch")
	}
}

// The MCP server caps a result at 64 KiB and takes no --max-json-bytes. An
// answer it cut is asked for again from the CLI; one it did not is kept.
func TestAWarmBlastThatCameBackCutIsReaskedOfTheCLI(t *testing.T) {
	for _, tc := range []struct {
		mode    string
		wantCLI bool
	}{{"warm-ok", false}, {"cut-blast", true}} {
		t.Run(tc.mode, func(t *testing.T) {
			root := t.TempDir()
			logFile := filepath.Join(t.TempDir(), "calls.log")
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			c := New(makeWarmPRGateHelperBin(t, tc.mode, root, logFile), root)
			c.EnableWarmMCPContext(ctx)
			defer c.Close()
			b, err := c.Blast(ctx, "HEAD~1")
			if err != nil {
				t.Fatal(err)
			}
			if b.Truncation != nil {
				t.Errorf("the cut warm answer was returned: %+v", b.Truncation)
			}
			log, err := os.ReadFile(logFile)
			if err != nil {
				t.Fatal(err)
			}
			if !strings.Contains(string(log), "mcp_call:devmap_blast") {
				t.Errorf("blast did not go over warm MCP:\n%s", log)
			}
			wantArgv := "cli:--json blast --since HEAD~1 --max-json-bytes=" + strconv.Itoa(blastJSONBudget)
			if got := strings.Contains(string(log), wantArgv); got != tc.wantCLI {
				t.Errorf("CLI re-asked = %t, want %t:\n%s", got, tc.wantCLI, log)
			}
		})
	}
}

// The bundle is cut as one document, and a cut findings list reads as a clean
// stage, so no part of a cut bundle is used.
func TestACutPRGateBundleIsRefused(t *testing.T) {
	const doc = `{"schema":"dc.prgate_bundle/v1"%s}`
	if _, err := DecodePRGateBundle([]byte(fmt.Sprintf(doc, ""))); err != nil {
		t.Fatalf("uncut bundle: %v", err)
	}
	for _, marker := range []string{
		`,"truncated":true`,
		`,"truncated":true,"result_truncation":{"arrays":[{"pointer":"/diff_check/findings","kept":1,"total":9}],"arrays_total":1,"budget_bytes":10,"original_bytes":20}`,
		`,"result_truncation":"yes"`,
	} {
		if b, err := DecodePRGateBundle([]byte(fmt.Sprintf(doc, marker))); err == nil {
			t.Errorf("%s: accepted %+v", marker, b)
		}
	}
}
