package prgate

import (
	"context"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

func TestQualifyBlastAccessProvenanceAndPrivacy(t *testing.T) {
	t.Run("distinguishes_mutating_readonly_and_unrecorded_with_zero_symbol_leak", func(t *testing.T) {
		b := cleanBlast()
		b.AccessProvenance = &devmap.BlastAccessProvenance{
			Supported:            true,
			MutatingSeedsCount:   2,
			ReadOnlySeedsCount:   1,
			UnrecordedSitesCount: 3,
			WalkTruncated:        true,
		}
		q := QualifyBlast(b, nil, testHead)
		if q.Error {
			t.Fatalf("unexpected blast error: %+v", q)
		}
		if !q.AccessProvenanceAvailable || q.MutatingSeedsCount != 2 || q.ReadOnlySeedsCount != 1 || q.UnrecordedSitesCount != 3 {
			t.Fatalf("unexpected access provenance counts: %+v", q)
		}
		var codes []string
		for _, d := range q.Degraded {
			codes = append(codes, d.Code)
		}
		if !strings.Contains(strings.Join(codes, ","), BlastDegUnrecordedWriteSites) ||
			!strings.Contains(strings.Join(codes, ","), BlastDegAccessWalkTruncated) {
			t.Fatalf("expected unrecorded and truncated degraded codes, got %+v", q.Degraded)
		}

		rep := Evaluate(EvalInput{
			Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
			Range: cleanRange(), Blast: b,
		})
		if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
			t.Fatalf("unrecorded/truncated access provenance must degrade outcome, got %s/%d", rep.Outcome, rep.ExitCode)
		}
		md := RenderMarkdown(rep)
		sarifBytes, err := RenderSARIF(rep)
		if err != nil {
			t.Fatalf("RenderSARIF: %v", err)
		}
		sarif := string(sarifBytes)
		for _, secret := range []string{"SECRET_SYMBOL_NAME_DO_NOT_LEAK", "IMPACTED_SYMBOL_DO_NOT_LEAK"} {
			if strings.Contains(md, secret) {
				t.Errorf("Markdown leaked raw symbol %q:\n%s", secret, md)
			}
			if strings.Contains(sarif, secret) {
				t.Errorf("SARIF leaked raw symbol %q:\n%s", secret, sarif)
			}
		}
		if !strings.Contains(md, "| Mutating seeds (DevMap) | 2 |") ||
			!strings.Contains(md, "| Read-only seeds (DevMap) | 1 |") ||
			!strings.Contains(md, "| Unrecorded access sites (DevMap) | 3 |") {
			t.Errorf("Markdown missing access provenance summary counts:\n%s", md)
		}
	})

	t.Run("older_binary_unsupported_continues_with_notice_and_never_marks_readonly", func(t *testing.T) {
		b := cleanBlast()
		b.AccessProvenance = &devmap.BlastAccessProvenance{
			Supported:          false,
			ReadOnlySeedsCount: 99, // must be ignored/zeroed when unsupported
		}
		q := QualifyBlast(b, nil, testHead)
		if q.Error || len(q.Degraded) != 0 {
			t.Fatalf("older binary fallback must not error or degrade blast: err=%t degraded=%+v", q.Error, q.Degraded)
		}
		if q.AccessProvenanceAvailable || q.ReadOnlySeedsCount != 0 || q.MutatingSeedsCount != 0 {
			t.Fatalf("unsupported binary must report unavailable and zero counts, got %+v", q)
		}
		if len(q.Notices) != 1 || q.Notices[0].Code != BlastNoticeAccessProvenanceUnavailable {
			t.Fatalf("expected unavailable notice, got %+v", q.Notices)
		}
		rep := Evaluate(EvalInput{
			Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
			Range: cleanRange(), Blast: b,
		})
		if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
			t.Fatalf("pr-gate should continue normally on older binary with notice, got %s/%d", rep.Outcome, rep.ExitCode)
		}
	})
}

func writeFakeAccessDevmap(t *testing.T, script string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "devmap")
	if err := os.WriteFile(bin, []byte(script), 0o700); err != nil { // #nosec G306 -- test executable
		t.Fatal(err)
	}
	return bin
}

func TestCollectAccessProvenanceOlderBinaryFallback(t *testing.T) {
	bin := writeFakeAccessDevmap(t, `#!/bin/sh
echo "error: unrecognized subcommand 'access'" >&2
exit 2
`)
	root := t.TempDir()
	seeds := []devmap.BlastSeed{
		{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::Mutate", StartLine: 1, EndLine: 5},
	}

	summary := CollectAccessProvenance(context.Background(), bin, root, seeds, AccessProvenanceOptions{})
	if !summary.Probed || summary.Available {
		t.Fatalf("summary = %+v, want Probed=true Available=false", summary)
	}

	notices := ClassifyAccessProvenance(summary)
	if len(notices) != 1 || notices[0].Code != AccessNoticeUnavailable {
		t.Fatalf("notices = %+v, want single %s notice", notices, AccessNoticeUnavailable)
	}

	// Older binary fallback must NOT degrade or change exit code semantics.
	rep := Evaluate(EvalInput{
		Mode:             "enforce",
		BaseSHA:          testBase,
		HeadSHA:          testHead,
		MergeBaseSHA:     testBase,
		Range:            cleanRange(),
		Blast:            cleanBlast(),
		AccessProvenance: summary,
	})
	if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass || len(rep.Degraded) != 0 {
		t.Fatalf("older binary fallback changed outcome/exit: outcome=%s exit=%d degraded=%+v", rep.Outcome, rep.ExitCode, rep.Degraded)
	}
	found := false
	for _, n := range rep.Notices {
		if n.Code == AccessNoticeUnavailable {
			found = true
		}
	}
	if !found {
		t.Fatalf("report notices missing %s: %+v", AccessNoticeUnavailable, rep.Notices)
	}
}

func TestCollectAccessProvenanceSeparatesUnrecordedFromReadOnly(t *testing.T) {
	// Four seeds:
	// 1) Mutate: has writes + 0 unrecorded -> mutating
	// 2) ReadOnly: 0 writes + 0 unrecorded + not truncated -> read-only
	// 3) UnrecordedOnly: 0 writes + 3 unrecorded -> NOT read-only, counts unrecorded
	// 4) TruncatedOnly: 0 writes + 0 unrecorded + truncated=true -> NOT read-only, counts truncated
	bin := writeFakeAccessDevmap(t, `#!/bin/sh
if [ "$1" = "access" ] && [ "$2" = "--help" ]; then
  echo "Usage: devmap access [OPTIONS] <SYMBOL>"
  exit 0
fi
sym=""
for arg in "$@"; do sym="$arg"; done
case "$sym" in
  pkg/a.go::Mutate)
    printf '{"symbol":"SECRET_MUTATE_SYMBOL","writes":[{"file_path":"pkg/a.go","line":4}],"reads":[],"truncated":false,"unrecorded_sites":1}\n'
    ;;
  pkg/a.go::ReadOnly)
    printf '{"symbol":"SECRET_READ_SYMBOL","writes":[],"reads":[{"file_path":"pkg/a.go","line":10}],"truncated":false,"unrecorded_sites":0}\n'
    ;;
  pkg/a.go::UnrecordedOnly)
    printf '{"symbol":"SECRET_UNREC_SYMBOL","writes":[],"reads":[{"file_path":"pkg/a.go","line":15}],"truncated":false,"unrecorded_sites":[{"file_path":"pkg/a.go","line":16},{"file_path":"pkg/a.go","line":17},{"file_path":"pkg/a.go","line":18}]}\n'
    ;;
  pkg/a.go::TruncatedOnly)
    printf '{"symbol":"SECRET_TRUNC_SYMBOL","writes":[],"reads":[],"truncated":true,"unrecorded_sites":0}\n'
    ;;
  *)
    echo "STDERR_SECRET_SENTINEL" >&2
    exit 1
    ;;
esac
`)
	root := t.TempDir()
	seeds := []devmap.BlastSeed{
		{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::Mutate", StartLine: 1, EndLine: 5},
		{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::ReadOnly", StartLine: 8, EndLine: 12},
		{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::UnrecordedOnly", StartLine: 14, EndLine: 20},
		{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::TruncatedOnly", StartLine: 22, EndLine: 26},
	}

	summary := CollectAccessProvenance(context.Background(), bin, root, seeds, AccessProvenanceOptions{})
	if !summary.Available {
		t.Fatalf("summary.Available = false, want true")
	}
	if summary.MutatingSeeds != 1 {
		t.Errorf("MutatingSeeds = %d, want 1", summary.MutatingSeeds)
	}
	if summary.ReadOnlySeeds != 1 {
		t.Errorf("ReadOnlySeeds = %d, want 1 (unrecorded and truncated seeds must never collapse into read-only)", summary.ReadOnlySeeds)
	}
	if summary.UnrecordedSites != 4 {
		t.Errorf("UnrecordedSites = %d, want 4 (1 from Mutate + 3 from UnrecordedOnly)", summary.UnrecordedSites)
	}
	if summary.TruncatedWalks != 1 {
		t.Errorf("TruncatedWalks = %d, want 1", summary.TruncatedWalks)
	}

	rep := Evaluate(EvalInput{
		Mode:             "enforce",
		BaseSHA:          testBase,
		HeadSHA:          testHead,
		MergeBaseSHA:     testBase,
		Range:            cleanRange(),
		Blast:            cleanBlast(),
		AccessProvenance: summary,
	})
	if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
		t.Fatalf("advisory access provenance altered outcome/exit: %+v", rep)
	}
	if rep.Summary.MutatingSeeds != 1 || rep.Summary.ReadOnlySeeds != 1 || rep.Summary.UnrecordedSites != 4 {
		t.Fatalf("unexpected summary counts: %+v", rep.Summary)
	}

	codes := map[string]bool{}
	for _, n := range rep.Notices {
		codes[n.Code] = true
	}
	for _, want := range []string{
		AccessNoticeMutatingSeeds,
		AccessNoticeReadOnlySeeds,
		AccessNoticeUnrecordedSites,
		AccessNoticeTruncated,
	} {
		if !codes[want] {
			t.Errorf("missing expected notice code %q in %+v", want, rep.Notices)
		}
	}

	// Privacy invariant: symbol names and stderr must never appear in any output surface.
	md := RenderMarkdown(rep)
	jsBytes, err := RenderJSON(rep)
	if err != nil {
		t.Fatal(err)
	}
	sarifBytes, err := RenderSARIF(rep)
	if err != nil {
		t.Fatal(err)
	}
	ann := strings.Join(RenderAnnotations(rep), "\n")
	for _, secret := range []string{
		"SECRET_MUTATE_SYMBOL",
		"SECRET_READ_SYMBOL",
		"SECRET_UNREC_SYMBOL",
		"SECRET_TRUNC_SYMBOL",
		"STDERR_SECRET_SENTINEL",
	} {
		if strings.Contains(md, secret) || strings.Contains(string(jsBytes), secret) ||
			strings.Contains(string(sarifBytes), secret) || strings.Contains(ann, secret) {
			t.Errorf("privacy leak: %q appeared in rendered prgate output", secret)
		}
	}
	if !strings.Contains(md, "Mutating seeds (advisory)") || !strings.Contains(md, "Unrecorded access sites (advisory)") {
		t.Errorf("Markdown missing advisory summary rows:\n%s", md)
	}
}

func TestCollectAccessProvenanceBoundsExecution(t *testing.T) {
	t.Run("timeout kills process group and marks truncated", func(t *testing.T) {
		bin := writeFakeAccessDevmap(t, `#!/bin/sh
if [ "$1" = "access" ] && [ "$2" = "--help" ]; then
  echo "Usage: devmap access <SYMBOL>"
  exit 0
fi
sleep 30 & wait
`)
		seeds := []devmap.BlastSeed{
			{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::Slow", StartLine: 1, EndLine: 5},
		}
		start := time.Now()
		summary := CollectAccessProvenance(context.Background(), bin, t.TempDir(), seeds, AccessProvenanceOptions{
			Timeout: 200 * time.Millisecond,
		})
		elapsed := time.Since(start)
		if elapsed > 3*time.Second {
			t.Fatalf("timeout took %s, expected prompt process-group kill", elapsed)
		}
		if !summary.Available || summary.TruncatedWalks == 0 || summary.ReadOnlySeeds != 0 {
			t.Fatalf("timed-out run should mark truncated and never read-only: %+v", summary)
		}
	})

	t.Run("output overflow is bounded and marks truncated", func(t *testing.T) {
		bin := writeFakeAccessDevmap(t, `#!/bin/sh
if [ "$1" = "access" ] && [ "$2" = "--help" ]; then
  echo "Usage: devmap access <SYMBOL>"
  exit 0
fi
head -c 4096 /dev/zero | tr '\0' 'a'
`)
		seeds := []devmap.BlastSeed{
			{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::Big", StartLine: 1, EndLine: 5},
		}
		summary := CollectAccessProvenance(context.Background(), bin, t.TempDir(), seeds, AccessProvenanceOptions{
			MaxOutputBytes: 256,
		})
		if !summary.Available || summary.TruncatedWalks != 1 || summary.ReadOnlySeeds != 0 {
			t.Fatalf("overflow run should mark truncated and never read-only: %+v", summary)
		}
	})

	t.Run("max seeds cap omits excess deterministically", func(t *testing.T) {
		bin := writeFakeAccessDevmap(t, `#!/bin/sh
if [ "$1" = "access" ] && [ "$2" = "--help" ]; then
  echo "Usage: devmap access <SYMBOL>"
  exit 0
fi
printf '{"writes":[],"reads":[],"truncated":false,"unrecorded_sites":0}\n'
`)
		seeds := []devmap.BlastSeed{
			{FilePath: "pkg/c.go", QualifiedName: "pkg/c.go::C", StartLine: 1, EndLine: 2},
			{FilePath: "pkg/a.go", QualifiedName: "pkg/a.go::A", StartLine: 1, EndLine: 2},
			{FilePath: "pkg/b.go", QualifiedName: "pkg/b.go::B", StartLine: 1, EndLine: 2},
		}
		summary := CollectAccessProvenance(context.Background(), bin, t.TempDir(), seeds, AccessProvenanceOptions{
			MaxSeeds: 2,
		})
		if summary.SeedsChecked != 2 || summary.SeedsOmitted != 1 || summary.TruncatedWalks != 1 || summary.ReadOnlySeeds != 2 {
			t.Fatalf("unexpected capped summary: %+v", summary)
		}
	})
}
