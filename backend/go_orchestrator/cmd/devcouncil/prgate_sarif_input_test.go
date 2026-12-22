package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestPRGateE2ESARIFInput(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	writeRepoFile(t, repo, "clean.sarif", `{"version":"2.1.0","runs":[{"results":[]}]}`)
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
	scans := t.TempDir()
	scan := func(name, uri string) string {
		p := filepath.Join(scans, name)
		doc := `{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"semgrep"}},"results":[{"ruleId":"r1","level":"error","locations":[{"physicalLocation":{"artifactLocation":{"uri":"` + uri + `"},"region":{"startLine":2}}}]}]}]}`
		if err := os.WriteFile(p, []byte(doc), 0o600); err != nil {
			t.Fatal(err)
		}
		return p
	}
	changed := scan("changed.sarif", "file://"+filepath.ToSlash(repo)+"/app.go")
	unchanged := scan("unchanged.sarif", "lib/old.go")
	link := filepath.Join(scans, "link.sarif")
	if err := os.Symlink(filepath.Join(repo, "clean.sarif"), link); err != nil {
		t.Fatal(err)
	}

	run := func(args ...string) (int, prgate.Report, string) {
		t.Helper()
		stdout, restoreOut := swapStdout(t)
		stderr, restoreErr := swapStderr(t)
		code := dispatch(append([]string{
			"pr-gate", "--repo", repo, "--base", base, "--head", head,
			"--devmap", devmapBin, "--dcverify", dcverifyBin,
		}, args...))
		restoreErr()
		restoreOut()
		var rep prgate.Report
		if code != prgate.ExitUsage {
			if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
				t.Fatalf("stdout json: %v\n%s\n%s", err, stdout.String(), stderr.String())
			}
		}
		return code, rep, stderr.String()
	}

	code, rep, _ := run("--sarif-input", unchanged, "--sarif-input", changed)
	if code != prgate.ExitFail || len(rep.Findings) != 1 {
		t.Fatalf("exit=%d findings=%+v, want one blocking finding", code, rep.Findings)
	}
	if f := rep.Findings[0]; f.GapType != "external_sast" || f.Tool != "semgrep" || f.RuleID != "r1" || f.Path != "app.go" || f.Line != 2 || !f.Blocking {
		t.Fatalf("finding = %+v", f)
	}
	if code, rep, _ := run("--sarif-input", unchanged); code != prgate.ExitPass || len(rep.Findings) != 0 {
		t.Fatalf("result outside the diff: exit=%d findings=%+v", code, rep.Findings)
	}
	code, rep, _ = run("--sarif-input", filepath.Join(scans, "absent.sarif"))
	if code != prgate.ExitError || !slices.ContainsFunc(rep.Degraded, func(d prgate.DegradedItem) bool { return d.Code == prgate.DegradedSARIFUnreadable }) {
		t.Fatalf("missing report: exit=%d degraded=%+v", code, rep.Degraded)
	}

	for name, tc := range map[string]struct{ value, want string }{
		"empty":                    {"", "path is empty"},
		"blank":                    {"  ", "path is empty"},
		"in repository":            {filepath.Join(repo, "clean.sarif"), "inside repository"},
		"symlink into repository":  {link, "inside repository"},
		"not yet written, in repo": {filepath.Join(repo, "later.sarif"), "inside repository"},
	} {
		if code, _, stderr := run("--sarif-input", tc.value); code != prgate.ExitUsage || !strings.Contains(stderr, tc.want) {
			t.Errorf("%s: exit=%d stderr=%q, want usage error %q", name, code, stderr, tc.want)
		}
	}
}
