package prgate

import (
	"context"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

func TestHashSymbolKeyDeterministicAndNormalized(t *testing.T) {
	h1 := HashSymbolKey("", "src/lib.rs", "pkg::compute")
	h2 := HashSymbolKey("", "./src\\lib.rs", "  pkg::compute  ")
	if h1 != h2 {
		t.Fatalf("normalized hashes differ: %q vs %q", h1, h2)
	}
	if h1 != "sha256:f3e8937277a7230bc1dd1747afd4d529b4b99399b410ea317c65fc219d97d252" {
		t.Fatalf("cross-language hash vector mismatch: got %q", h1)
	}
	if !strings.HasPrefix(h1, "sha256:") || len(h1) != len("sha256:")+64 {
		t.Fatalf("unexpected hash format: %q", h1)
	}
	salted := HashSymbolKey("repo-salt-1", "src/lib.rs", "pkg::compute")
	if salted == h1 {
		t.Fatalf("salted hash must differ from unsalted hash")
	}
	if strings.Contains(h1, "compute") || strings.Contains(salted, "compute") {
		t.Fatalf("raw symbol name leaked into hash")
	}
}

func TestParseClaimNoteHandlesCatSortUniqNDJSON(t *testing.T) {
	c1 := BranchSymbolClaim{
		Schema:       ClaimsSchemaVersion,
		Branch:       "refs/heads/feat/a",
		HeadSHA:      testHead,
		ChangedFiles: []string{"pkg/a.go"},
		SymbolHashes: []string{HashSymbolKey("", "pkg/a.go", "pkg.Alpha")},
	}
	c2 := BranchSymbolClaim{
		Schema:       ClaimsSchemaVersion,
		Branch:       "refs/heads/feat/b",
		HeadSHA:      testHead,
		Salt:         "s1",
		ChangedFiles: []string{"pkg/b.go"},
		SymbolHashes: []string{HashSymbolKey("s1", "pkg/b.go", "pkg.Beta")},
	}
	b1, err := json.Marshal(c1)
	if err != nil {
		t.Fatalf("marshal c1: %v", err)
	}
	b2, err := json.Marshal(c2)
	if err != nil {
		t.Fatalf("marshal c2: %v", err)
	}
	merged := append(append(b1, '\n'), b2...)
	parsed, err := ParseClaimNote(merged)
	if err != nil {
		t.Fatalf("ParseClaimNote failed: %v", err)
	}
	if len(parsed) != 2 {
		t.Fatalf("got %d claims, want 2", len(parsed))
	}
}

func TestEvaluateSymbolCollisionEnforceAdvisoryAndPrivacy(t *testing.T) {
	secretSym := "SUPER_SECRET_INTERNAL_FN_NAME"
	blast := cleanBlast()
	blast.Seeds = []devmap.BlastSeed{
		{FilePath: "pkg/a.go", QualifiedName: secretSym, StartLine: 10, EndLine: 20},
	}
	peerClaim := BranchSymbolClaim{
		Schema:       ClaimsSchemaVersion,
		Branch:       "refs/heads/feat/peer-secret-branch",
		HeadSHA:      strings.Repeat("3", 40),
		Salt:         "custom-salt",
		ChangedFiles: []string{"pkg/a.go"},
		SymbolHashes: []string{HashSymbolKey("custom-salt", "pkg/a.go", secretSym)},
	}
	matches := MatchBlastSeedsAgainstClaims(blast.Seeds, []BranchSymbolClaim{peerClaim}, testHead)
	if len(matches) != 1 {
		t.Fatalf("got %d collision matches, want 1", len(matches))
	}

	// Enforce mode -> blocking failure (exit 1).
	repEnforce := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        blast,
		Collisions: &CollisionCheckResult{
			Checked:             true,
			NotesRefFound:       true,
			PeerBranchesChecked: 1,
			Collisions:          matches,
		},
	})
	if repEnforce.Outcome != OutcomeFailure || repEnforce.ExitCode != ExitFail {
		t.Fatalf("enforce collision: outcome=%q exit=%d, want failure/1", repEnforce.Outcome, repEnforce.ExitCode)
	}
	if repEnforce.Summary.BlockingFindings != 1 {
		t.Fatalf("blocking_findings = %d, want 1", repEnforce.Summary.BlockingFindings)
	}
	if len(repEnforce.Findings) != 1 || repEnforce.Findings[0].GapType != GapTypeSymbolCollision {
		t.Fatalf("unexpected findings: %+v", repEnforce.Findings)
	}

	// Privacy invariant: neither raw symbol name nor peer branch name leaks into any output.
	jsonBytes, err := RenderJSON(repEnforce)
	if err != nil {
		t.Fatalf("RenderJSON: %v", err)
	}
	md := RenderMarkdown(repEnforce)
	sarifBytes, err := RenderSARIF(repEnforce)
	if err != nil {
		t.Fatalf("RenderSARIF: %v", err)
	}
	anns := RenderAnnotations(repEnforce)
	combined := string(jsonBytes) + "\n" + md + "\n" + string(sarifBytes) + "\n" + strings.Join(anns, "\n")
	if strings.Contains(combined, secretSym) {
		t.Fatalf("raw symbol name leaked into PR Gate outputs")
	}
	if strings.Contains(combined, "peer-secret-branch") {
		t.Fatalf("peer branch name leaked into PR Gate outputs")
	}

	// Advisory mode -> non-blocking advisory finding (exit 0).
	repAdv := Evaluate(EvalInput{
		Mode:         "advisory",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        blast,
		Collisions: &CollisionCheckResult{
			Checked:             true,
			NotesRefFound:       true,
			PeerBranchesChecked: 1,
			Collisions:          matches,
		},
	})
	if repAdv.Outcome != OutcomeSuccess || repAdv.ExitCode != ExitPass {
		t.Fatalf("advisory collision: outcome=%q exit=%d, want success/0", repAdv.Outcome, repAdv.ExitCode)
	}
	if repAdv.Summary.AdvisoryFindings != 1 || repAdv.Summary.BlockingFindings != 0 {
		t.Fatalf("advisory counts: %+v", repAdv.Summary)
	}
}

func TestEvaluateCollisionCheckIncompleteFailsClosed(t *testing.T) {
	rep := Evaluate(EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
		Collisions: &CollisionCheckResult{
			Checked:          true,
			NotesRefFound:    true,
			Incomplete:       true,
			IncompleteReason: "claim_note_malformed",
		},
	})
	if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
		t.Fatalf("incomplete collision check: outcome=%q exit=%d, want error/2", rep.Outcome, rep.ExitCode)
	}
	found := false
	for _, d := range rep.Degraded {
		if d.Code == DegradedCollisionCheckIncomplete {
			found = true
			break
		}
	}
	if !found {
		t.Fatalf("expected degraded code %q in %+v", DegradedCollisionCheckIncomplete, rep.Degraded)
	}
}

func TestCheckRemoteClaimCollisionsRealGitRepo(t *testing.T) {
	dir := t.TempDir()
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.CommandContext(context.Background(), "git", args...)
		proc.ConfigureGroup(cmd)
		cmd.Dir = dir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=Test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=Test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}

	runGit("init", "-b", "main")
	if err := os.WriteFile(filepath.Join(dir, "a.go"), []byte("package a\nfunc Foo() {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", "a.go")
	runGit("commit", "-m", "base")
	baseSHA := runGit("rev-parse", "HEAD")

	// Create peer branch commit and place it under refs/remotes/origin/feat-peer.
	runGit("checkout", "-b", "feat-peer")
	if err := os.WriteFile(filepath.Join(dir, "a.go"), []byte("package a\nfunc Foo() { _ = 1 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("commit", "-am", "peer edit")
	peerSHA := runGit("rev-parse", "HEAD")
	runGit("update-ref", "refs/remotes/origin/feat-peer", peerSHA)

	// Attach compact JSON symbol claim note on peerSHA in refs/notes/waylode-claims.
	claim := BranchSymbolClaim{
		Schema:       ClaimsSchemaVersion,
		Branch:       "refs/heads/feat-peer",
		HeadSHA:      peerSHA,
		ChangedFiles: []string{"a.go"},
		SymbolHashes: []string{HashSymbolKey("", "a.go", "a.Foo")},
	}
	claimJSON, err := json.Marshal(claim)
	if err != nil {
		t.Fatal(err)
	}
	runGit("notes", "--ref="+ClaimsNotesRef, "add", "-f", "-m", string(claimJSON), peerSHA)

	// Switch to current PR branch based on main (never checking out peer branch).
	runGit("checkout", "-b", "feat-current", "main")
	if err := os.WriteFile(filepath.Join(dir, "a.go"), []byte("package a\nfunc Foo() { _ = 2 }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("commit", "-am", "current PR edit")
	headSHA := runGit("rev-parse", "HEAD")

	gitSess, err := proc.NewGitSession(dir)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}

	blast := &devmap.Blast{
		Change:       baseSHA + ".." + headSHA,
		Complete:     true,
		ChangedFiles: []devmap.BlastChangedFile{{Path: "a.go", Status: "modified"}},
		Seeds:        []devmap.BlastSeed{{FilePath: "a.go", QualifiedName: "a.Foo", StartLine: 2, EndLine: 2}},
	}

	res := CheckRemoteClaimCollisions(context.Background(), gitSess, blast, headSHA, baseSHA)
	if !res.NotesRefFound || res.Incomplete {
		t.Fatalf("unexpected collision check result: %+v", res)
	}
	if res.PeerBranchesChecked != 1 {
		t.Fatalf("PeerBranchesChecked = %d, want 1", res.PeerBranchesChecked)
	}
	if len(res.Collisions) != 1 || res.Collisions[0].Path != "a.go" || res.Collisions[0].PeerHeadSHA != peerSHA {
		t.Fatalf("unexpected collisions: %+v", res.Collisions)
	}

	// Seeds devmap cut to fit a byte budget were never compared: the match that
	// survived stands, and the check says it is incomplete.
	blast.Truncation = &devmap.BlastTruncation{ArraysTotal: 1, Arrays: []devmap.BlastTruncatedArray{{Pointer: "/seeds", Kept: 1, Total: 9}}}
	res = CheckRemoteClaimCollisions(context.Background(), gitSess, blast, headSHA, baseSHA)
	if len(res.Collisions) != 1 || !res.Incomplete || res.IncompleteReason != "blast_seeds_truncated" {
		t.Fatalf("cut seeds: %+v", res)
	}
}
