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

// claimRepo is a base commit, a peer branch that edits a.go and carries a claim
// on a.Foo, and a current PR head that edits a.go too.
type claimRepo struct {
	dir, base, peer, head string
	git                   *proc.GitSession
	blast                 *devmap.Blast
	run                   func(args ...string) string
	write                 func(body string)
}

func newClaimRepo(t *testing.T) claimRepo {
	t.Helper()
	r := claimRepo{dir: t.TempDir()}
	r.run = func(args ...string) string {
		t.Helper()
		cmd := exec.CommandContext(context.Background(), "git", args...)
		proc.ConfigureGroup(cmd)
		cmd.Dir = r.dir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=Test", "GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=Test", "GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	r.write = func(body string) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(r.dir, "a.go"), []byte("package a\nfunc Foo() { "+body+" }\n\n// Kept apart so edits to Foo and Bar merge cleanly.\n\nfunc Bar() {}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	r.run("init", "-b", "main")
	r.write("")
	r.run("add", "a.go")
	r.run("commit", "-m", "base")
	r.base = r.run("rev-parse", "HEAD")

	r.run("checkout", "-b", "feat-peer")
	r.write("_ = 1")
	r.run("commit", "-am", "peer edit")
	r.peer = r.run("rev-parse", "HEAD")
	r.run("update-ref", "refs/remotes/origin/feat-peer", r.peer)
	claim, err := json.Marshal(BranchSymbolClaim{
		Schema: ClaimsSchemaVersion, Branch: "refs/heads/feat-peer", HeadSHA: r.peer,
		ChangedFiles: []string{"a.go"}, SymbolHashes: []string{HashSymbolKey("", "a.go", "a.Foo")},
	})
	if err != nil {
		t.Fatal(err)
	}
	r.run("notes", "--ref="+ClaimsNotesRef, "add", "-m", string(claim), r.peer)
	r.head = r.commitHead(r.base)

	if r.git, err = proc.NewGitSession(r.dir); err != nil {
		t.Fatal(err)
	}
	r.blast = &devmap.Blast{Complete: true, Seeds: []devmap.BlastSeed{{FilePath: "a.go", QualifiedName: "a.Foo", StartLine: 2, EndLine: 2}}}
	return r
}

// commitHead commits the PR's edit of a.go on top of from.
func (r claimRepo) commitHead(from string) string {
	r.run("checkout", "-B", "feat-current", from)
	r.write("_ = 2")
	r.run("commit", "-am", "current PR edit")
	return r.run("rev-parse", "HEAD")
}

// commitBarOnMain checks out main and commits an edit to a.go away from Foo.
func (r claimRepo) commitBarOnMain(t *testing.T) {
	t.Helper()
	r.run("checkout", "main")
	path := filepath.Join(r.dir, "a.go")
	src, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	edited := strings.Replace(string(src), "func Bar() {}", "func Bar() { _ = 3 }", 1)
	if err := os.WriteFile(path, []byte(edited), 0o644); err != nil {
		t.Fatal(err)
	}
	r.run("commit", "-am", "base edits Bar")
}

func (r claimRepo) check(ctx context.Context, head, base string) CollisionCheckResult {
	return CheckRemoteClaimCollisions(ctx, r.git, r.blast, head, base)
}

func TestCheckRemoteClaimCollisionsUnreadableNotesRefIsIncomplete(t *testing.T) {
	r := newClaimRepo(t)
	if res := r.check(context.Background(), r.head, r.base); len(res.Collisions) != 1 || res.Incomplete {
		t.Fatalf("live check: %+v", res)
	}

	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if res := r.check(ctx, r.head, r.base); !res.Incomplete {
		t.Fatalf("cancelled check read as notes ref absent: %+v", res)
	}

	notesRef := filepath.Join(r.dir, ".git", filepath.FromSlash(ClaimsNotesRef))
	for _, content := range []string{"not an object id\n", "ref: refs/notes/nowhere\n"} {
		if err := os.WriteFile(notesRef, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
		if res := r.check(context.Background(), r.head, r.base); !res.Incomplete {
			t.Fatalf("notes ref holding %q read as absent: %+v", content, res)
		}
	}

	if err := os.Remove(notesRef); err != nil {
		t.Fatal(err)
	}
	if res := r.check(context.Background(), r.head, r.base); res.Incomplete || res.NotesRefFound {
		t.Fatalf("absent notes ref: %+v", res)
	}
}

func TestCheckRemoteClaimCollisionsIgnoresLandedPeers(t *testing.T) {
	t.Run("merged into base", func(t *testing.T) {
		r := newClaimRepo(t)
		r.run("checkout", "main")
		r.run("merge", "--no-ff", "-m", "merge peer", r.peer)
		base := r.run("rev-parse", "HEAD")
		res := r.check(context.Background(), r.commitHead(base), base)
		if len(res.Collisions) != 0 || res.Incomplete || res.PeerBranchesChecked != 0 {
			t.Fatalf("merged peer still active: %+v", res)
		}
	})
	t.Run("contained in head only", func(t *testing.T) {
		r := newClaimRepo(t)
		res := r.check(context.Background(), r.commitHead(r.peer), r.base)
		if len(res.Collisions) != 0 || res.Incomplete {
			t.Fatalf("the PR's own older commit collides with it: %+v", res)
		}
	})
	t.Run("squash-merged into base", func(t *testing.T) {
		r := newClaimRepo(t)
		r.run("checkout", "main")
		r.run("merge", "--squash", r.peer)
		r.run("commit", "-m", "squash peer")
		base := r.run("rev-parse", "HEAD")
		res := r.check(context.Background(), r.commitHead(base), base)
		if len(res.Collisions) != 0 || res.Incomplete {
			t.Fatalf("squash-merged peer still active: %+v", res)
		}
	})
	t.Run("squash-merged after base changed the same file", func(t *testing.T) {
		r := newClaimRepo(t)
		r.commitBarOnMain(t)
		r.run("merge", "--squash", r.peer)
		r.run("commit", "-m", "squash peer")
		base := r.run("rev-parse", "HEAD")
		res := r.check(context.Background(), r.commitHead(base), base)
		if len(res.Collisions) != 0 || res.Incomplete {
			t.Fatalf("squash-merged peer still active: %+v", res)
		}
	})
	t.Run("open peer after base changed the same file", func(t *testing.T) {
		r := newClaimRepo(t)
		r.commitBarOnMain(t)
		base := r.run("rev-parse", "HEAD")
		res := r.check(context.Background(), r.commitHead(base), base)
		if len(res.Collisions) != 1 {
			t.Fatalf("open peer was dropped: %+v", res)
		}
	})
	t.Run("open peer behind a moved base", func(t *testing.T) {
		r := newClaimRepo(t)
		r.run("checkout", "main")
		r.run("commit", "--allow-empty", "-m", "base moves")
		base := r.run("rev-parse", "HEAD")
		res := r.check(context.Background(), r.commitHead(base), base)
		if len(res.Collisions) != 1 {
			t.Fatalf("open peer was dropped: %+v", res)
		}
	})
	t.Run("ancestry unavailable", func(t *testing.T) {
		r := newClaimRepo(t)
		res := r.check(context.Background(), r.head, strings.Repeat("a", 40))
		if len(res.Collisions) != 1 {
			t.Fatalf("a base git cannot read dropped a peer: %+v", res)
		}
	})
}
