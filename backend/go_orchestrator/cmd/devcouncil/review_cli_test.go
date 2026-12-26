package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// reviewRepo is a git repository with one commit and a task store holding
// TASK-1, with the test-built dcstore first on PATH.
func reviewRepo(t *testing.T) string {
	t.Helper()
	bin := testsupport.DCStore(t)
	t.Setenv("PATH", filepath.Dir(bin)+string(os.PathListSeparator)+os.Getenv("PATH"))
	git := testsupport.Tool(t, "git")
	root := t.TempDir()
	for _, args := range [][]string{{"init", "-q", root}, {"-C", root, "commit", "-q", "--allow-empty", "-m", "base"}} {
		cmd := exec.Command(git, args...)
		cmd.Env = append(os.Environ(), "GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@e.invalid",
			"GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@e.invalid")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
	}
	if err := os.WriteFile(filepath.Join(root, "a.go"), []byte("package a\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if code, out := cli(t, "task", "create", "--id", "TASK-1", "--title", "t", "--project-root", root); code != 0 {
		t.Fatalf("task create: %d %s", code, out)
	}
	return root
}

// cli runs one host command and returns its exit code and everything it wrote.
func cli(t *testing.T, args ...string) (int, string) {
	t.Helper()
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch(args)
	restoreErr()
	restoreOut()
	return code, stdout.String() + stderr.String()
}

func writeRecord(t *testing.T, subject string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "review.json")
	record := map[string]any{
		"schema": 2, "task_id": "TASK-1", "acceptance_criterion_id": "AC-1",
		"subject_hash": subject, "harness": "test", "criterion_sha256": strings.Repeat("e", 64),
		"rubric":    map[string]any{"path": "docs/rubric.md", "sha256": strings.Repeat("c", 64)},
		"isolation": map[string]any{"probe": "passed"},
		"reviewers": []any{
			map[string]any{"id": "a", "persona": "critic", "status": "completed"},
			map[string]any{"id": "b", "persona": "critic", "status": "completed"},
		},
		"findings": []any{},
		"verdict":  "passed",
	}
	data, err := json.Marshal(record)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

// reviewKey makes a signing key with `review keygen` and returns its path.
func reviewKey(t *testing.T) string {
	t.Helper()
	keyPath := filepath.Join(t.TempDir(), "k.json")
	code, out := cli(t, "review", "keygen", "--key-id", "test", "--out", keyPath)
	if code != 0 {
		t.Fatalf("keygen: %d %s", code, out)
	}
	if runtime.GOOS == "windows" {
		// Windows has no mode bits to assert; what matters is that keygen's
		// owner-only DACL passes the check the loader enforces.
		if _, _, err := dc.LoadSigningKey(keyPath); err != nil {
			t.Fatalf("keygen's key file was refused: %v", err)
		}
		return keyPath
	}
	info, err := os.Stat(keyPath)
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode().Perm() != 0o600 {
		t.Fatalf("key file mode %o, want 600", info.Mode().Perm())
	}
	return keyPath
}

func TestReviewSubjectNamesTheWorkingTree(t *testing.T) {
	root := reviewRepo(t)
	want, err := verify.WorkingTreeSubject(context.Background(), root)
	if err != nil {
		t.Fatal(err)
	}
	code, out := cli(t, "review", "subject", "--project-root", root)
	if code != 0 || strings.TrimSpace(out) != want {
		t.Fatalf("exit %d, out %q, want %q", code, out, want)
	}
}

// A record round-trips, and the receipt says whether verify will use it: only
// while the working tree is the content reviewed.
func TestReviewRecordAndListRoundTrip(t *testing.T) {
	root := reviewRepo(t)
	subject, err := verify.WorkingTreeSubject(context.Background(), root)
	if err != nil {
		t.Fatal(err)
	}
	key := reviewKey(t)
	code, out := cli(t, "review", "record", "--file", writeRecord(t, subject), "--sign-key", key, "--json", "--project-root", root)
	if code != 0 {
		t.Fatalf("record: %d %s", code, out)
	}
	var receipt struct {
		OK      bool  `json:"ok"`
		ID      int64 `json:"review_id"`
		Matches bool  `json:"matches_working_tree"`
	}
	if err := json.Unmarshal([]byte(out), &receipt); err != nil || !receipt.OK || receipt.ID <= 0 || !receipt.Matches {
		t.Fatalf("receipt %s (%v)", out, err)
	}

	if err := os.WriteFile(filepath.Join(root, "a.go"), []byte("package a // edited\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	code, out = cli(t, "review", "record", "--file", writeRecord(t, subject), "--sign-key", key, "--project-root", root)
	if code != 0 || !strings.Contains(out, "verify will not use this review") {
		t.Fatalf("a record of content that has moved was not flagged: %d %s", code, out)
	}

	code, out = cli(t, "review", "list", "--task", "TASK-1", "--criterion", "AC-1", "--json", "--project-root", root)
	if code != 0 {
		t.Fatalf("list: %d %s", code, out)
	}
	var listed struct {
		Reviews []struct {
			ID      int64           `json:"review_id"`
			Subject string          `json:"subject_hash"`
			Record  json.RawMessage `json:"record"`
		} `json:"reviews"`
	}
	if err := json.Unmarshal([]byte(out), &listed); err != nil || len(listed.Reviews) != 2 ||
		listed.Reviews[1].ID != receipt.ID || listed.Reviews[0].Subject != subject || len(listed.Reviews[0].Record) == 0 {
		t.Fatalf("list %s (%v)", out, err)
	}
}

// An unsigned record with no --sign-key is refused: the stored record must
// carry a signature verify can check.
func TestAnUnsignedRecordWithoutASigningKeyIsRefused(t *testing.T) {
	root := reviewRepo(t)
	subject, err := verify.WorkingTreeSubject(context.Background(), root)
	if err != nil {
		t.Fatal(err)
	}
	code, out := cli(t, "review", "record", "--file", writeRecord(t, subject), "--project-root", root)
	if code != 1 || !(strings.Contains(out, "signature") || strings.Contains(out, "key_id")) {
		t.Fatalf("an unsigned record was not refused: exit %d: %s", code, out)
	}
	if code, out := cli(t, "review", "list", "--task", "TASK-1", "--project-root", root); code != 0 || !strings.Contains(out, "no reviews recorded") {
		t.Fatalf("exit %d: %s", code, out)
	}
}

func TestAMalformedReviewIsRefusedAndNothingIsRecorded(t *testing.T) {
	root := reviewRepo(t)
	bad := filepath.Join(t.TempDir(), "bad.json")
	if err := os.WriteFile(bad, []byte(`{"schema":1,"task_id":"TASK-1","approved":true}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if code, out := cli(t, "review", "record", "--file", bad, "--project-root", root); code != 1 || !strings.Contains(out, "approved") {
		t.Fatalf("exit %d: %s", code, out)
	}
	if code, out := cli(t, "review", "list", "--task", "TASK-1", "--project-root", root); code != 0 || !strings.Contains(out, "no reviews recorded") {
		t.Fatalf("exit %d: %s", code, out)
	}
}

func TestReviewUsageErrors(t *testing.T) {
	for _, args := range [][]string{
		{"review"},
		{"review", "approve"},
		{"review", "record"},
		{"review", "record", "--file"},
		{"review", "list"},
		{"review", "subject", "extra"},
	} {
		if code, out := cli(t, args...); code != 2 {
			t.Errorf("%v: exit %d, want 2: %s", args, code, out)
		}
	}
}

// waiverRoot is a repository directory that trusts one key, and that key.
func waiverRoot(t *testing.T) (root, key string) {
	t.Helper()
	root, key = t.TempDir(), reviewKey(t)
	keyID, priv, err := dc.LoadSigningKey(key)
	if err != nil {
		t.Fatal(err)
	}
	line, err := dc.PublicSignerLine(keyID, priv)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, dc.ReviewSignersRel), []byte(`{"signers":[`+line+`]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "a.py"),
		[]byte("def parse():\n    # allow-stub: waiting on the v2 API\n    raise NotImplementedError\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	return root, key
}

// The waiver the command writes is one verify honours, for the stub it names
// and nothing else.
func TestReviewWaiveStubWritesAWaiverVerifyHonours(t *testing.T) {
	root, key := waiverRoot(t)
	waive := func(extra ...string) (int, string) {
		return cli(t, append([]string{"review", "waive-stub", "--sign-key", key, "--project-root", root}, extra...)...)
	}
	code, out := waive("--path", "./a.py", "--reason", "waiting on the v2 API", "--task", "TASK-1", "--json")
	var receipt struct {
		OK          bool `json:"ok"`
		Added       bool `json:"added"`
		MarkerFound bool `json:"marker_found"`
	}
	if err := json.Unmarshal([]byte(out), &receipt); err != nil || code != 0 || !receipt.OK || !receipt.Added || !receipt.MarkerFound {
		t.Fatalf("exit %d: %s (%v)", code, out, err)
	}
	// A second waiver joins the first; repeating one adds nothing.
	if code, out := waive("--path", "b.py", "--reason", "a <b> & c"); code != 0 || !strings.Contains(out, "waives nothing until") {
		t.Fatalf("a waiver for a stub that is not there was not flagged: exit %d: %s", code, out)
	}
	if code, out := waive("--path", "b.py", "--reason", "a <b> & c"); code != 0 || !strings.Contains(out, "already holds") {
		t.Fatalf("exit %d: %s", code, out)
	}

	set, err := dc.LoadStubWaivers(root)
	if err != nil || len(set.Waivers) != 2 {
		t.Fatalf("waivers %+v (%v), want 2", set, err)
	}
	signers, err := dc.LoadReviewSigners(root)
	if err != nil {
		t.Fatal(err)
	}
	const message = "stub allowed: waiting on the v2 API (was: added code whose body is a placeholder)"
	for _, tc := range []struct {
		task, path, message string
		want                bool
	}{
		{"TASK-1", "a.py", message, true},
		{"TASK-2", "a.py", message, false},
		{"TASK-1", "c.py", message, false},
		{"TASK-1", "a.py", "stub allowed: some other reason", false},
		{"TASK-2", "b.py", "stub allowed: a <b> & c", true},
	} {
		if got := set.Authorizes(tc.task, tc.path, tc.message, signers); got != tc.want {
			t.Errorf("Authorizes(%s, %s, %q) = %v, want %v", tc.task, tc.path, tc.message, got, tc.want)
		}
	}
}

// dcverify trims comment punctuation from both ends of a declared reason before
// verify matches it. The text a person copies from the comment must still sign a
// waiver that covers the stub, so each row goes through the real dcverify.
func TestReviewWaiveStubCoversAReasonDcverifyTrims(t *testing.T) {
	bin := testsupport.DCVerify(t)
	for _, tc := range []struct{ name, path, open, reason, end string }{
		{"plain", "a.py", "# allow-stub: ", "waiting on the v2 API", ""},
		{"closing parenthesis", "a.py", "# allow-stub: ", "waiting on the parser rewrite (v2)", ""},
		{"trailing slash", "a.py", "# allow-stub: ", "see https://tracker.example/issue/12/", ""},
		{"trailing star", "a.py", "# allow-stub: ", "port from C*", ""},
		{"trailing arrow", "a.py", "# allow-stub: ", "moves to the new parser ->", ""},
		{"opening parenthesis", "a.py", "# allow-stub: ", "(v2) parser rewrite", ""},
		{"leading equals", "a.py", "# allow-stub: ", "== the old parser", ""},
		{"marker in capitals", "a.py", "# ALLOW-STUB: ", "waiting on the v2 API", ""},
		{"block comment", "a.rs", "/* allow-stub: ", "waiting on the parser (v2)", " */"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root, key := waiverRoot(t)
			marker := "    " + tc.open + tc.reason + tc.end
			lines := []string{"def parse():", marker, "    raise NotImplementedError"}
			if tc.path == "a.rs" {
				lines = []string{"pub fn parse() {", marker, "    todo!()", "}"}
			}
			if err := os.WriteFile(filepath.Join(root, tc.path), []byte(strings.Join(lines, "\n")+"\n"), 0o600); err != nil {
				t.Fatal(err)
			}
			code, out := cli(t, "review", "waive-stub", "--path", tc.path, "--reason", tc.reason, "--sign-key", key, "--project-root", root, "--json")
			if code != 0 || !strings.Contains(strings.ReplaceAll(out, " ", ""), `"marker_found":true`) {
				t.Fatalf("exit %d: %s", code, out)
			}

			in := verify.Input{
				Task:     &store.Task{ID: "TASK-1", PlannedFiles: []dc.PlannedFile{{Path: tc.path, AllowedChange: dc.ChangeCreate}}},
				GateMode: "enforce", ChangedFiles: []string{tc.path}, WorkPresent: true, Rigor: dcverify.New(bin, root),
				DiffContent: fmt.Sprintf("diff --git a/%[1]s b/%[1]s\nnew file mode 100644\n--- /dev/null\n+++ b/%[1]s\n@@ -0,0 +1,%[2]d @@\n+%[3]s\n",
					tc.path, len(lines), strings.Join(lines, "\n+")),
			}
			stubGaps := func() (declared, blocking int) {
				gaps, _ := verify.Run(context.Background(), in)
				for _, g := range gaps {
					if strings.HasPrefix(g.GapType, "stub_") {
						declared++
						if g.Blocking {
							blocking++
						}
					}
				}
				return declared, blocking
			}
			if declared, blocking := stubGaps(); declared == 0 || blocking == 0 {
				t.Fatalf("without a waiver: %d stub gaps, %d blocking; want the stub to block", declared, blocking)
			}
			var err error
			if in.StubWaivers, err = dc.LoadStubWaivers(root); err != nil {
				t.Fatal(err)
			}
			if in.StubSigners, err = dc.LoadReviewSigners(root); err != nil {
				t.Fatal(err)
			}
			if declared, blocking := stubGaps(); declared == 0 || blocking != 0 {
				t.Errorf("with waiver %+v: %d stub gaps, %d blocking; want the stub waived", in.StubWaivers.Waivers, declared, blocking)
			}
		})
	}
}

// Whatever would leave a waiver verify does not honour, or a waivers file it
// cannot trust, is refused and leaves the file as it was.
func TestReviewWaiveStubRefusesAndWritesNothing(t *testing.T) {
	root, key := waiverRoot(t)
	untrusted := filepath.Join(t.TempDir(), "other.json")
	if code, out := cli(t, "review", "keygen", "--key-id", "other", "--out", untrusted); code != 0 {
		t.Fatalf("keygen: %d %s", code, out)
	}
	file := filepath.Join(root, dc.StubWaiversRel)
	for name, tc := range map[string]struct {
		args []string
		code int
	}{
		"no key":            {[]string{"--path", "a.py", "--reason", "r"}, 2},
		"no reason":         {[]string{"--path", "a.py", "--sign-key", key}, 2},
		"blank reason":      {[]string{"--path", "a.py", "--reason", "  ", "--sign-key", key}, 2},
		"only punctuation":  {[]string{"--path", "a.py", "--reason", "(-->)", "--sign-key", key}, 2},
		"two-line reason":   {[]string{"--path", "a.py", "--reason", "a\nb", "--sign-key", key}, 2},
		"reason not UTF-8":  {[]string{"--path", "a.py", "--reason", "a\xffb", "--sign-key", key}, 2},
		"absolute path":     {[]string{"--path", "/etc/passwd", "--reason", "r", "--sign-key", key}, 2},
		"path outside":      {[]string{"--path", "../a.py", "--reason", "r", "--sign-key", key}, 2},
		"the repository":    {[]string{"--path", ".", "--reason", "r", "--sign-key", key}, 2},
		"untrusted key":     {[]string{"--path", "a.py", "--reason", "r", "--sign-key", untrusted}, 1},
		"missing key file":  {[]string{"--path", "a.py", "--reason", "r", "--sign-key", key + ".no"}, 1},
		"an extra argument": {[]string{"--path", "a.py", "--reason", "r", "--sign-key", key, "x"}, 2},
	} {
		if code, out := cli(t, append([]string{"review", "waive-stub", "--project-root", root}, tc.args...)...); code != tc.code {
			t.Errorf("%s: exit %d, want %d: %s", name, code, tc.code, out)
		}
		if _, err := os.Lstat(file); !os.IsNotExist(err) {
			t.Fatalf("%s: a waivers file was written (%v)", name, err)
		}
	}

	const damaged = `{"waivers":[{"path":"a.py"`
	if err := os.WriteFile(file, []byte(damaged), 0o600); err != nil {
		t.Fatal(err)
	}
	if code, out := cli(t, "review", "waive-stub", "--path", "a.py", "--reason", "r", "--sign-key", key, "--project-root", root); code != 1 {
		t.Errorf("a damaged waivers file: exit %d, want 1: %s", code, out)
	}
	if got, err := os.ReadFile(file); err != nil || string(got) != damaged {
		t.Errorf("the damaged file was replaced: %q (%v)", got, err)
	}
}
