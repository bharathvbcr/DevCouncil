package prgateapp

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// dedupRepo is a repository whose branches stand for open pull requests.
type dedupRepo struct {
	t    *testing.T
	dir  string
	base string
	env  []string
}

func newDedupRepo(t *testing.T, files map[string]string) *dedupRepo {
	t.Helper()
	r := &dedupRepo{t: t, dir: t.TempDir()}
	r.env = append(allowlistedSubprocessEnv(t.TempDir(), t.TempDir()),
		"GIT_TERMINAL_PROMPT=0", "GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL=/dev/null")
	runGit(t, r.dir, "init", "-q", "-b", "main")
	runGit(t, r.dir, "config", "user.email", "test@example.com")
	runGit(t, r.dir, "config", "user.name", "Test")
	r.base = r.commit(files)
	return r
}

func (r *dedupRepo) commit(files map[string]string) string {
	r.t.Helper()
	for name, content := range files {
		if err := os.WriteFile(filepath.Join(r.dir, name), []byte(content), 0o644); err != nil {
			r.t.Fatal(err)
		}
	}
	runGit(r.t, r.dir, "add", "-A")
	runGit(r.t, r.dir, "commit", "-q", "-m", "change")
	return runGit(r.t, r.dir, "rev-parse", "HEAD")
}

// branch commits files on a new branch from start and returns its head.
func (r *dedupRepo) branch(start string, files map[string]string) string {
	r.t.Helper()
	runGit(r.t, r.dir, "checkout", "-q", "--detach", start)
	return r.commit(files)
}

// dedup compares target with one sibling and returns the report and its check.
func (r *dedupRepo) dedup(devmapBin, target, sibling, siblingBase string) (DedupReport, CheckRunRequest) {
	r.t.Helper()
	report := runLocalDedupWithDevMap(context.Background(), r.dir, r.env, devmapBin, r.base, target, "main",
		[]SiblingPR{{Number: 9, HeadSHA: sibling, BaseSHA: siblingBase}}, 1, nil)
	if len(report.Overlaps) != 1 {
		r.t.Fatalf("want the sibling listed as one overlap, got %+v (degraded %v)", report.Overlaps, report.Degraded)
	}
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	return report, srv.buildDedupCheckRun(context.Background(), target, report)
}

func servicesTOML(one, two string) string {
	section := func(name, extra string) string {
		return "[" + name + "]\nhost = \"a\"\nport = 1\nretries = 3\n" + extra + "timeout = 5\nlog = \"x\"\ntrace = 0\n\n"
	}
	return "# services\n\n" + section("service", one) + section("service", two)
}

func TestDedupPatchIDMatchAtAnotherPositionIsAdvisory(t *testing.T) {
	r := newDedupRepo(t, map[string]string{"services.toml": servicesTOML("", "")})
	target := r.branch(r.base, map[string]string{"services.toml": servicesTOML("read_only = true\n", "")})
	sibling := r.branch(r.base, map[string]string{"services.toml": servicesTOML("", "read_only = true\n")})

	report, check := r.dedup("", target, sibling, r.base)
	ov := report.Overlaps[0]
	if ov.PatchID == "" || ov.PatchID != report.TargetPatchID {
		t.Fatalf("fixture must give both changes one patch-id, got %q and %q", report.TargetPatchID, ov.PatchID)
	}
	if ov.DuplicatePatch || ov.SafeAutoClose || report.HasBlockingCollision() {
		t.Fatalf("changes to different services must not be duplicates: %+v", ov)
	}
	if ov.HasConflict || len(report.Degraded) != 0 {
		t.Fatalf("want a clean conflict check, got %+v degraded=%v", ov, report.Degraded)
	}
	if check.Conclusion != "success" || !strings.Contains(check.Output.Summary, "Sibling PR #9 has the same patch-id") {
		t.Fatalf("want success with an advisory note, got %s:\n%s", check.Conclusion, check.Output.Summary)
	}
}

func TestDedupPatchIDMatchWithOtherIndentIsNotADuplicate(t *testing.T) {
	src := "def f(xs):\n    for x in xs:\n        use(x)\n%s    return 1\n"
	r := newDedupRepo(t, map[string]string{"f.py": fmt.Sprintf(src, "")})
	target := r.branch(r.base, map[string]string{"f.py": fmt.Sprintf(src, "        log(xs)\n")})
	sibling := r.branch(r.base, map[string]string{"f.py": fmt.Sprintf(src, "    log(xs)\n")})

	report, _ := r.dedup("", target, sibling, r.base)
	ov := report.Overlaps[0]
	if ov.PatchID != report.TargetPatchID {
		t.Fatalf("fixture must give both changes one patch-id")
	}
	if ov.DuplicatePatch || ov.SafeAutoClose {
		t.Fatalf("a line inside a loop is not a duplicate of one after it: %+v", ov)
	}
	if !ov.HasConflict {
		t.Fatalf("the conflict check must still run: %+v", ov)
	}
}

// The same change opened from an older commit of the base branch is a duplicate
// although the two heads have different trees.
func TestDedupConfirmsDuplicateFromAnotherBase(t *testing.T) {
	r := newDedupRepo(t, map[string]string{"services.toml": servicesTOML("", ""), "other.txt": "1\n"})
	oldBase := r.base
	change := map[string]string{"services.toml": servicesTOML("read_only = true\n", "")}
	sibling := r.branch(oldBase, change)
	r.base = r.branch(oldBase, map[string]string{"other.txt": "2\n"})
	target := r.branch(r.base, change)

	report, check := r.dedup("", target, sibling, oldBase)
	if ov := report.Overlaps[0]; !ov.DuplicatePatch || !ov.SafeAutoClose || check.Conclusion != "failure" {
		t.Fatalf("want a confirmed duplicate, got %+v (%s)", ov, check.Conclusion)
	}
}

// fingerprintDevMap is a devmap stand-in for `diff-fingerprint`: it records the
// webhook secret and HOME it was given, and fails for the listed head commits.
func fingerprintDevMap(t *testing.T, envLog string, failHeads ...string) string {
	t.Helper()
	testsupport.RequireShellFakes(t)
	fail := "none"
	if len(failHeads) > 0 {
		fail = "*" + strings.Join(failHeads, "*|*") + "*"
	}
	return writeExecutable(t, filepath.Join(t.TempDir(), "devmap"), fmt.Sprintf(`#!/bin/sh
printf 'secret=%%s home=%%s toolchain=%%s\n' "${DEVCOUNCIL_WEBHOOK_SECRET:-}" "${HOME:-}" "${GOTOOLCHAIN:-}" >> %q
case "$*" in
  %s) exit 1 ;;
esac
echo '{"schema_version":1,"type1_hash":"","type2_hash":"","non_ast_digest":"","complete":false}'
`, envLog, fail))
}

func TestDedupFingerprintFailureFallsBackAndIsAdvisory(t *testing.T) {
	src := "package calc\n\nfunc Sum(xs []int) int {\n\ttotal := 0\n\tfor _, x := range xs {\n\t\ttotal += x\n\t}\n%s\treturn total\n}\n%s"
	r := newDedupRepo(t, map[string]string{"calc.go": fmt.Sprintf(src, "", "")})
	target := r.branch(r.base, map[string]string{"calc.go": fmt.Sprintf(src, "\ttotal++\n", "")})
	duplicate := r.branch(r.base, map[string]string{"calc.go": fmt.Sprintf(src, "\ttotal++\n", "\n// trailing note\n")})
	different := r.branch(r.base, map[string]string{"calc.go": fmt.Sprintf(src, "", "\nconst N = 1\n")})

	for _, tc := range []struct {
		name    string
		sibling string
		fail    string
		code    string
		want    bool
	}{
		{"sibling", duplicate, duplicate, "sibling_fingerprint_failed_pr_9", true},
		{"target", duplicate, target, "target_fingerprint_failed", true},
		{"not a duplicate", different, different, "sibling_fingerprint_failed_pr_9", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			bin := fingerprintDevMap(t, filepath.Join(t.TempDir(), "env.log"), tc.fail)
			report, check := r.dedup(bin, target, tc.sibling, r.base)
			if got := report.Overlaps[0]; got.DuplicatePatch != tc.want || got.HasConflict {
				t.Fatalf("duplicate = %v (conflict %v), want %v", got.DuplicatePatch, got.HasConflict, tc.want)
			}
			if len(report.Degraded) != 0 {
				t.Fatalf("a missing fingerprint must not degrade the check: %v", report.Degraded)
			}
			if !strings.Contains(check.Output.Summary, "`"+tc.code+"`") {
				t.Fatalf("summary does not report %s:\n%s", tc.code, check.Output.Summary)
			}
			if want := map[bool]string{true: "failure", false: "success"}[tc.want]; check.Conclusion != want {
				t.Fatalf("conclusion = %s, want %s", check.Conclusion, want)
			}
		})
	}
}

func TestDedupDevMapDoesNotInheritServerEnvironment(t *testing.T) {
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "topsecret")
	r := newDedupRepo(t, map[string]string{"a.txt": "1\n"})
	target := r.branch(r.base, map[string]string{"a.txt": "2\n"})
	sibling := r.branch(r.base, map[string]string{"a.txt": "3\n"})
	envLog := filepath.Join(t.TempDir(), "env.log")
	r.dedup(fingerprintDevMap(t, envLog), target, sibling, r.base)

	raw, err := os.ReadFile(envLog)
	if err != nil {
		t.Fatal(err)
	}
	home := strings.TrimPrefix(r.env[slices.IndexFunc(r.env, func(kv string) bool { return strings.HasPrefix(kv, "HOME=") })], "HOME=")
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if want := "secret= home=" + home + " toolchain=local"; line != want {
			t.Fatalf("devmap ran with %q, want %q", line, want)
		}
	}
}
