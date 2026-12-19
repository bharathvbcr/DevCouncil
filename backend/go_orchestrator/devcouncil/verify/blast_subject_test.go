package verify_test

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func writeFakeBlastDevMap(t *testing.T, statusJSON, blastJSON, sigsJSON string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell fake devmap helper")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "devmap")
	script := fmt.Sprintf(`#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    status)
      cat <<'JSON'
%s
JSON
      exit 0
      ;;
    blast)
      cat <<'JSON'
%s
JSON
      exit 0
      ;;
    signatures)
      cat <<'JSON'
%s
JSON
      exit 0
      ;;
    manifest)
      echo 'Usage: devmap manifest --graph-output <PATH>'
      exit 0
      ;;
  esac
done
echo '{}'
`, statusJSON, blastJSON, sigsJSON)
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

const freshStatusJSON = `{"db_path":"/tmp/devmap.sqlite","generation_id":1,"node_count":10,"edge_count":5,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":1,"expected_schema_version":1,"host_contract_version":4,"reader_ready":true,"query_ready":true,"capabilities":{"blast":true}}`

func makeBlastJSON(baseSHA, headSHA, unavailable, unattributed, extraChangedFiles string) string {
	changed := `[{"path":"pkg/target.go","status":{"kind":"modified"}}`
	if extraChangedFiles != "" {
		changed += "," + extraChangedFiles
	}
	changed += `]`
	return fmt.Sprintf(`{
  "change": "%s..%s",
  "complete": true,
  "changed_files": %s,
  "seeds": [{"file_path":"pkg/target.go","qualified_name":"pkg/target.go::Compute","start_line":3,"end_line":12}],
  "impacted": [{"distance":1,"file_path":"pkg/caller.go","qualified_name":"pkg/caller.go::Handle","confidence":1.0}],
  "tests": [],
  "unattributed": %s,
  "unavailable": %s
}`, baseSHA, headSHA, changed, unattributed, unavailable)
}

func makeSigsJSON(targetDecl, targetBody, callerDecl, callerBody, parseOutcome string) string {
	return fmt.Sprintf(`{
  "files": [
    {
      "path": "pkg/target.go",
      "language": "go",
      "parse_outcome": "%s",
      "file_exact": "aaaa000000000001",
      "symbols": [
        {"name":"Compute","qualified_name":"pkg/target.go::Compute","kind":"function","declaration_hash":"%s","body_exact":"%s","body_nodes":48}
      ]
    },
    {
      "path": "pkg/caller.go",
      "language": "go",
      "parse_outcome": "clean",
      "file_exact": "bbbb000000000001",
      "symbols": [
        {"name":"Handle","qualified_name":"pkg/caller.go::Handle","kind":"function","declaration_hash":"%s","body_exact":"%s","body_nodes":40}
      ]
    }
  ]
}`, parseOutcome, targetDecl, targetBody, callerDecl, callerBody)
}

func TestBlastASTSubjectSurvivesUnrelatedRebaseAndInvalidatesOnConeEdits(t *testing.T) {
	r := newSubjectRepo(t)
	r.run("branch", "-M", "main")
	r.write("pkg/target.go", "package pkg\nfunc Compute(x int) int { return x + 1 }\n")
	r.write("pkg/caller.go", "package pkg\nfunc Handle(x int) int { return Compute(x) }\n")
	r.write("unrelated.go", "package main\nfunc Unrelated() int { return 1 }\n")
	r.run("add", ".")
	r.run("commit", "-qm", "initial code")
	baseSHA := r.run("rev-parse", "HEAD")

	// Feature branch edits pkg/target.go.
	r.run("checkout", "-qb", "feat")
	r.write("pkg/target.go", "package pkg\nfunc Compute(x int) int { return x + 2 }\n")
	r.run("commit", "-qam", "feat change")
	featHead1 := r.run("rev-parse", "HEAD")

	sigs1 := makeSigsJSON("1111111111111111", "2222222222222222", "3333333333333333", "4444444444444444", "clean")
	bin1 := writeFakeBlastDevMap(t, freshStatusJSON, makeBlastJSON(baseSHA, featHead1, "[]", "[]", ""), sigs1)
	dm1 := devmap.New(bin1, r.root)
	subjBeforeRebase, err := verify.BlastASTSubjectWithClient(context.Background(), r.root, "main", dm1)
	if err != nil {
		t.Fatalf("BlastASTSubjectWithClient before rebase: %v", err)
	}
	if !strings.HasPrefix(subjBeforeRebase, verify.BlastASTSubjectPrefix) {
		t.Fatalf("expected blast-ast-sha256: prefix, got %q", subjBeforeRebase)
	}
	if !dc.ValidSubjectHash(subjBeforeRebase) {
		t.Fatalf("BlastASTSubject %q is not a valid dc.SubjectHash", subjBeforeRebase)
	}

	treeBeforeRebase := r.subject()

	// Advance main with an unrelated commit, then rebase feat onto new main.
	r.run("checkout", "-q", "main")
	r.write("unrelated.go", "package main\nfunc Unrelated() int { return 999 }\n")
	r.run("commit", "-qam", "unrelated main commit")
	newMainSHA := r.run("rev-parse", "HEAD")
	r.run("checkout", "-q", "feat")
	r.run("rebase", "-q", "main")
	featHead2 := r.run("rev-parse", "HEAD")

	treeAfterRebase := r.subject()
	if treeAfterRebase == treeBeforeRebase {
		t.Fatal("WorkingTreeSubject should change after rebasing onto an unrelated main commit")
	}

	bin2 := writeFakeBlastDevMap(t, freshStatusJSON, makeBlastJSON(newMainSHA, featHead2, "[]", "[]", ""), sigs1)
	dm2 := devmap.New(bin2, r.root)
	subjAfterRebase, err := verify.BlastASTSubjectWithClient(context.Background(), r.root, "main", dm2)
	if err != nil {
		t.Fatalf("BlastASTSubjectWithClient after rebase: %v", err)
	}
	if subjAfterRebase != subjBeforeRebase {
		t.Fatalf("BlastASTSubject changed across unrelated rebase: before=%q after=%q", subjBeforeRebase, subjAfterRebase)
	}

	// Verify judgeReview AND judgeTaskReview accept the signed blast-ast-sha256: review after rebase.
	rec := goodReview()
	rec.SubjectHash = subjBeforeRebase
	sr := stored(1, rec)

	in := reviewInput(t, true, sr)
	in.Reviews.Subject = treeAfterRebase
	in.Reviews.BlastSubject = subjAfterRebase
	gaps, _ := verify.Run(context.Background(), in)
	if len(gaps) != 0 {
		t.Fatalf("expected judgeReview to pass after unrelated rebase, got gaps=%+v", gaps)
	}

	// Task-level review gating (reviewer_required_on_hard) via judgeTaskReview.
	taskIn := reviewInput(t, false, sr)
	taskIn.Difficulty = "hard"
	taskIn.VerificationConfig = verify.VerificationConfig{
		Rigor: verify.RigorConfig{ReviewerRequiredOnHard: true},
	}
	taskIn.Reviews.Subject = treeAfterRebase
	taskIn.Reviews.BlastSubject = subjAfterRebase
	taskIn.Reviews.TaskReviews = []store.StoredReview{sr}
	taskGaps, _ := verify.Run(context.Background(), taskIn)
	if len(taskGaps) != 0 {
		t.Fatalf("expected judgeTaskReview to pass after unrelated rebase, got gaps=%+v", taskGaps)
	}

	// Changing logic inside the reviewed symbol changes blast-ast-sha256: and forces a fresh review.
	sigsBodyChanged := makeSigsJSON("1111111111111111", "9999999999999999", "3333333333333333", "4444444444444444", "clean")
	binBody := writeFakeBlastDevMap(t, freshStatusJSON, makeBlastJSON(newMainSHA, featHead2, "[]", "[]", ""), sigsBodyChanged)
	subjBodyChanged, err := verify.BlastASTSubjectWithClient(context.Background(), r.root, "main", devmap.New(binBody, r.root))
	if err != nil {
		t.Fatalf("BlastASTSubjectWithClient body changed: %v", err)
	}
	if subjBodyChanged == subjBeforeRebase {
		t.Fatal("BlastASTSubject must change when reviewed symbol body_exact changes")
	}

	inBody := reviewInput(t, true, sr)
	inBody.Reviews.Subject = treeAfterRebase
	inBody.Reviews.BlastSubject = subjBodyChanged
	if gaps, _ := verify.Run(context.Background(), inBody); len(gaps) == 0 {
		t.Fatal("expected judgeReview to fail when reviewed symbol body_exact changed")
	}

	// Changing logic inside a 1-hop caller changes blast-ast-sha256: and forces a fresh review.
	sigsCallerChanged := makeSigsJSON("1111111111111111", "2222222222222222", "3333333333333333", "8888888888888888", "clean")
	binCaller := writeFakeBlastDevMap(t, freshStatusJSON, makeBlastJSON(newMainSHA, featHead2, "[]", "[]", ""), sigsCallerChanged)
	subjCallerChanged, err := verify.BlastASTSubjectWithClient(context.Background(), r.root, "main", devmap.New(binCaller, r.root))
	if err != nil {
		t.Fatalf("BlastASTSubjectWithClient caller changed: %v", err)
	}
	if subjCallerChanged == subjBeforeRebase {
		t.Fatal("BlastASTSubject must change when 1-hop blast caller body_exact changes")
	}

	inCaller := reviewInput(t, true, sr)
	inCaller.Reviews.Subject = treeAfterRebase
	inCaller.Reviews.BlastSubject = subjCallerChanged
	if gaps, _ := verify.Run(context.Background(), inCaller); len(gaps) == 0 {
		t.Fatal("expected judgeReview to fail when 1-hop caller body_exact changed")
	}
}

func TestBlastASTSubjectFailsClosedToWorkingTreeSubject(t *testing.T) {
	r := newSubjectRepo(t)
	r.run("branch", "-M", "main")
	r.write("pkg/target.go", "package pkg\nfunc Compute(x int) int { return x + 1 }\n")
	r.run("add", ".")
	r.run("commit", "-qm", "init")
	baseSHA := r.run("rev-parse", "HEAD")

	r.run("checkout", "-qb", "feat")
	r.write("pkg/target.go", "package pkg\nfunc Compute(x int) int { return x + 2 }\n")
	r.run("commit", "-qam", "feat")
	headSHA := r.run("rev-parse", "HEAD")

	wantTree := r.subject()
	cleanSigs := makeSigsJSON("1111111111111111", "2222222222222222", "3333333333333333", "4444444444444444", "clean")

	cases := []struct {
		name   string
		status string
		blast  string
		sigs   string
	}{
		{
			name:   "unavailable_present",
			status: freshStatusJSON,
			blast:  makeBlastJSON(baseSHA, headSHA, `[{"kind":"impact_incomplete","depth":3,"reached":10}]`, "[]", ""),
			sigs:   cleanSigs,
		},
		{
			name:   "uncovered_unattributed",
			status: freshStatusJSON,
			blast:  makeBlastJSON(baseSHA, headSHA, "[]", `[{"path":"pkg/target.go","reason":{"kind":"outside_every_symbol"}}]`, ""),
			sigs:   cleanSigs,
		},
		{
			name:   "stale_index_status",
			status: strings.ReplaceAll(freshStatusJSON, `"is_fresh":true`, `"is_fresh":false`),
			blast:  makeBlastJSON(baseSHA, headSHA, "[]", "[]", ""),
			sigs:   cleanSigs,
		},
		{
			name:   "stale_blast_head_mismatch",
			status: freshStatusJSON,
			blast:  makeBlastJSON(baseSHA, baseSHA, "[]", "[]", ""),
			sigs:   cleanSigs,
		},
		{
			name:   "partial_parse_syntax_error",
			status: freshStatusJSON,
			blast:  makeBlastJSON(baseSHA, headSHA, "[]", "[]", ""),
			sigs:   makeSigsJSON("1111111111111111", "2222222222222222", "3333333333333333", "4444444444444444", "partial"),
		},
		{
			name:   "unsupported_language_unattributed",
			status: freshStatusJSON,
			blast:  makeBlastJSON(baseSHA, headSHA, "[]", `[{"path":"pkg/foo.zig","reason":{"kind":"file_not_indexed"}}]`, ""),
			sigs:   cleanSigs,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			bin := writeFakeBlastDevMap(t, tc.status, tc.blast, tc.sigs)
			got, err := verify.BlastASTSubjectWithClient(context.Background(), r.root, "main", devmap.New(bin, r.root))
			if err != nil {
				t.Fatalf("unexpected error: %v", err)
			}
			if got != wantTree {
				t.Fatalf("%s: got %q, want fail-closed tree subject %q", tc.name, got, wantTree)
			}
		})
	}

	// Dirty working tree must also fail closed to WorkingTreeSubject.
	r.write("pkg/target.go", "package pkg\nfunc Compute(x int) int { return x + 3 }\n")
	dirtyTree := r.subject()
	bin := writeFakeBlastDevMap(t, freshStatusJSON, makeBlastJSON(baseSHA, headSHA, "[]", "[]", ""), cleanSigs)
	got, err := verify.BlastASTSubjectWithClient(context.Background(), r.root, "main", devmap.New(bin, r.root))
	if err != nil {
		t.Fatalf("dirty worktree unexpected error: %v", err)
	}
	if got != dirtyTree {
		t.Fatalf("dirty worktree: got %q, want fail-closed tree subject %q", got, dirtyTree)
	}
}

func TestJudgeReviewAcceptsLegacyTreeSubjectWhenBlastSubjectPresent(t *testing.T) {
	legacy := goodReview()
	legacy.SubjectHash = reviewedSubject
	in := reviewInput(t, true, stored(1, legacy))
	in.Reviews.Subject = reviewedSubject
	in.Reviews.BlastSubject = "blast-ast-sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

	gaps, _ := verify.Run(context.Background(), in)
	if len(gaps) != 0 {
		t.Fatalf("legacy tree-sha256: review must still discharge when BlastSubject is set, got %+v", gaps)
	}
}
