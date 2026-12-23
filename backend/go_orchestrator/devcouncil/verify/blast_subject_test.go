package verify

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
)

func locateVerifyDevMapBinary(t *testing.T) string {
	t.Helper()
	candidates := []string{
		os.Getenv("DEVMAP_BIN"),
		filepath.Join("..", "..", "..", "..", "rust", "target", "debug", "devmap"),
		filepath.Join("..", "..", "..", "..", "rust", "target", "release", "devmap"),
	}
	for _, c := range candidates {
		if c == "" {
			continue
		}
		abs, err := filepath.Abs(c)
		if err != nil {
			continue
		}
		if info, err := os.Stat(abs); err == nil && !info.IsDir() {
			return abs
		}
	}
	t.Skip("devmap binary not built; skipping BlastASTSubject integration test")
	return ""
}

func gitExec(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

func buildDevMapIndex(t *testing.T, devmapBin, dir string) {
	t.Helper()
	cmd := exec.Command(devmapBin, "--root", dir, "build")
	cmd.Dir = dir
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("devmap build failed: %v\n%s", err, string(out))
	}
}

func writeTestSigners(t *testing.T, root, keyID string, priv ed25519.PrivateKey) dc.ReviewSigners {
	t.Helper()
	line, err := dc.PublicSignerLine(keyID, priv)
	if err != nil {
		t.Fatalf("PublicSignerLine: %v", err)
	}
	dir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "review_signers.json"), []byte(`{"signers":[`+line+`]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	signers, err := dc.LoadReviewSigners(root)
	if err != nil {
		t.Fatalf("LoadReviewSigners: %v", err)
	}
	return signers
}

func makeSignedReview(t *testing.T, root, taskID string, criterion dc.AcceptanceCriterion, subjectHash string, priv ed25519.PrivateKey) store.StoredReview {
	t.Helper()
	rubricPath := "RUBRIC.md"
	rubricBytes := []byte("# Rubric\nCheck correctness.\n")
	if err := os.WriteFile(filepath.Join(root, rubricPath), rubricBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	rubricSum := sha256.Sum256(rubricBytes)
	rec := dc.ReviewRecord{
		Schema:                dc.ReviewRecordSchema,
		TaskID:                taskID,
		AcceptanceCriterionID: criterion.ID,
		SubjectHash:           subjectHash,
		Harness:               "test",
		CriterionSHA256:       dc.CriterionDigest(criterion),
		Verdict:               dc.VerdictPassed,
		Rubric: dc.ReviewRubric{
			Path:   rubricPath,
			SHA256: hex.EncodeToString(rubricSum[:]),
		},
		Isolation: dc.ReviewIsolation{
			Probe: dc.IsolationPassed,
		},
		Reviewers: []dc.ReviewerRun{
			{ID: "r1", Persona: "critic", Status: dc.ReviewerCompleted},
			{ID: "r2", Persona: "critic", Status: dc.ReviewerCompleted},
		},
	}
	if err := rec.Sign("test-key", priv); err != nil {
		t.Fatalf("sign review: %v", err)
	}
	return store.StoredReview{
		ID:          1,
		RecordedAt:  "2026-12-19T00:00:00Z",
		SubjectHash: subjectHash,
		Record:      rec,
	}
}

func TestBlastASTSubject_RebasePreservesReviewAndCallerOrLogicChangeInvalidates(t *testing.T) {
	devmapBin := locateVerifyDevMapBinary(t)
	repoDir := t.TempDir()

	gitExec(t, repoDir, "init", "-b", "main")
	gitExec(t, repoDir, "config", "user.email", "test@example.com")
	gitExec(t, repoDir, "config", "user.name", "Test")

	coreRS := `pub fn core_calc(items: &[i64], factor: i64) -> i64 {
    let mut total: i64 = 0;
    for value in items {
        if *value > 0 {
            total += (*value) * factor;
        } else {
            total -= *value;
        }
    }
    if total > 1000 {
        return 1000;
    }
    total
}
`
	callerRS := `mod core;

pub fn caller_entry(items: &[i64]) -> i64 {
    let mut sum: i64 = 0;
    for i in 0..3 {
        let part = core::core_calc(items, i + 1);
        if part > 0 {
            sum += part;
        } else {
            sum -= part;
        }
    }
    sum
}
`
	unrelatedRS := `pub fn unrelated_helper(x: i64) -> i64 {
    let mut acc = x;
    for i in 0..5 {
        acc += i * 2;
    }
    acc
}
`
	if err := os.WriteFile(filepath.Join(repoDir, "core.rs"), []byte(coreRS), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repoDir, "caller.rs"), []byte(callerRS), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repoDir, "unrelated.rs"), []byte(unrelatedRS), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repoDir, "RUBRIC.md"), []byte("# Rubric\nCheck correctness.\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec(t, repoDir, "add", ".")
	gitExec(t, repoDir, "commit", "-m", "initial")

	// Feature branch modifies core_calc.
	gitExec(t, repoDir, "checkout", "-b", "feat")
	featCoreRS := strings.Replace(coreRS, "return 1000;", "return 2000;", 1)
	if err := os.WriteFile(filepath.Join(repoDir, "core.rs"), []byte(featCoreRS), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec(t, repoDir, "add", "core.rs")
	gitExec(t, repoDir, "commit", "-m", "feat: raise cap to 2000")

	buildDevMapIndex(t, devmapBin, repoDir)
	dm := devmap.New(devmapBin, repoDir)
	ctx := context.Background()

	subjBeforeRebase, err := BlastASTSubject(ctx, repoDir, "", dm)
	if err != nil {
		t.Fatalf("BlastASTSubject before rebase failed: %v", err)
	}
	if !strings.HasPrefix(subjBeforeRebase, BlastASTSubjectPrefix) {
		t.Fatalf("expected prefix %q, got %q", BlastASTSubjectPrefix, subjBeforeRebase)
	}
	if !dc.ValidSubjectHash(subjBeforeRebase) {
		t.Fatalf("BlastASTSubject %q failed dc.ValidSubjectHash", subjBeforeRebase)
	}

	// Sign a ReviewRecord bound to subjBeforeRebase.
	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	signers := writeTestSigners(t, repoDir, "test-key", priv)
	criterion := dc.AcceptanceCriterion{
		ID:          "AC-1",
		Description: "core_calc cap raised safely",
		Method:      dc.VerifyLLMReview,
	}
	signedReview := makeSignedReview(t, repoDir, "TASK-1", criterion, subjBeforeRebase, priv)

	// Advance main with an UNRELATED commit, then rebase feat onto main.
	gitExec(t, repoDir, "checkout", "main")
	newUnrelated := strings.Replace(unrelatedRS, "acc += i * 2;", "acc += i * 3;", 1)
	if err := os.WriteFile(filepath.Join(repoDir, "unrelated.rs"), []byte(newUnrelated), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec(t, repoDir, "add", "unrelated.rs")
	gitExec(t, repoDir, "commit", "-m", "main: unrelated change")

	gitExec(t, repoDir, "checkout", "feat")
	gitExec(t, repoDir, "rebase", "main")
	buildDevMapIndex(t, devmapBin, repoDir)

	// Rebase onto unrelated main commit must preserve BlastASTSubject!
	subjAfterRebase, err := BlastASTSubject(ctx, repoDir, "", dm)
	if err != nil {
		t.Fatalf("BlastASTSubject after rebase failed: %v", err)
	}
	if subjAfterRebase != subjBeforeRebase {
		t.Fatalf("expected BlastASTSubject preserved across unrelated rebase:\n before=%s\n  after=%s", subjBeforeRebase, subjAfterRebase)
	}

	// judgeReview and judgeTaskReview must accept the prior signed review even though WorkingTreeSubject changed!
	treeAfterRebase, err := WorkingTreeSubject(ctx, repoDir)
	if err != nil {
		t.Fatal(err)
	}
	ev := ReviewEvidence{
		Root:         repoDir,
		Subject:      treeAfterRebase,
		BlastSubject: subjAfterRebase,
		Signers:      signers,
		ByCriterion:  map[string][]store.StoredReview{"AC-1": {signedReview}},
		TaskReviews:  []store.StoredReview{signedReview},
	}
	if reasons, rec := judgeReview("TASK-1", criterion, ev); len(reasons) != 0 || rec == nil {
		t.Fatalf("judgeReview rejected valid blast-ast-sha256 review after unrelated rebase: %v", reasons)
	}
	if reasons, rec := judgeTaskReview("TASK-1", ev); len(reasons) != 0 || rec == nil {
		t.Fatalf("judgeTaskReview rejected valid blast-ast-sha256 review after unrelated rebase: %v", reasons)
	}

	// Backwards compatibility: a legacy tree-sha256 review must also still verify.
	legacyReview := makeSignedReview(t, repoDir, "TASK-1", criterion, treeAfterRebase, priv)
	evLegacy := ReviewEvidence{
		Root:        repoDir,
		Subject:     treeAfterRebase,
		Signers:     signers,
		ByCriterion: map[string][]store.StoredReview{"AC-1": {legacyReview}},
		TaskReviews: []store.StoredReview{legacyReview},
	}
	if reasons, rec := judgeReview("TASK-1", criterion, evLegacy); len(reasons) != 0 || rec == nil {
		t.Fatalf("judgeReview rejected legacy tree-sha256 review: %v", reasons)
	}

	// Modifying a 1-hop caller on main and rebasing MUST invalidate BlastASTSubject.
	gitExec(t, repoDir, "checkout", "main")
	changedCaller := strings.Replace(callerRS, "for i in 0..3 {", "for i in 0..4 {", 1)
	if err := os.WriteFile(filepath.Join(repoDir, "caller.rs"), []byte(changedCaller), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec(t, repoDir, "add", "caller.rs")
	gitExec(t, repoDir, "commit", "-m", "main: modify 1-hop caller")
	gitExec(t, repoDir, "checkout", "feat")
	gitExec(t, repoDir, "rebase", "main")
	buildDevMapIndex(t, devmapBin, repoDir)

	subjAfterCallerEdit, err := BlastASTSubject(ctx, repoDir, "", dm)
	if err != nil {
		t.Fatalf("BlastASTSubject after 1-hop caller edit failed: %v", err)
	}
	if subjAfterCallerEdit == subjBeforeRebase {
		t.Fatalf("expected BlastASTSubject to change after 1-hop caller edit")
	}

	// Modifying logic inside core_calc MUST change BlastASTSubject and invalidate the review.
	changedCore := strings.Replace(featCoreRS, "return 2000;", "return 3000;", 1)
	if err := os.WriteFile(filepath.Join(repoDir, "core.rs"), []byte(changedCore), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec(t, repoDir, "add", "core.rs")
	gitExec(t, repoDir, "commit", "-m", "feat: change cap to 3000")
	buildDevMapIndex(t, devmapBin, repoDir)

	subjAfterLogicEdit, err := BlastASTSubject(ctx, repoDir, "", dm)
	if err != nil {
		t.Fatalf("BlastASTSubject after logic edit failed: %v", err)
	}
	if subjAfterLogicEdit == subjBeforeRebase {
		t.Fatalf("expected BlastASTSubject to change after logic edit in reviewed symbol")
	}
	evInvalid := ReviewEvidence{
		Root:         repoDir,
		Subject:      treeAfterRebase,
		BlastSubject: subjAfterLogicEdit,
		Signers:      signers,
		ByCriterion:  map[string][]store.StoredReview{"AC-1": {signedReview}},
		TaskReviews:  []store.StoredReview{signedReview},
	}
	if reasons, _ := judgeReview("TASK-1", criterion, evInvalid); len(reasons) == 0 {
		t.Fatalf("expected judgeReview to reject review after logic edit")
	}

	// Fail-closed check: nil devmap client must return an error.
	if _, err := BlastASTSubject(ctx, repoDir, "", nil); err == nil {
		t.Fatalf("expected BlastASTSubject with nil client to fail closed")
	}
}

// A subject hashed over a cut blast would not move when a symbol that was cut
// does, so a cut answer must refuse, and callers fall back to the tree subject.
func TestBlastASTSubjectRefusesACutBlast(t *testing.T) {
	root := t.TempDir()
	t.Setenv(devmap.DevmapHomeEnv, "")
	dbPath := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
	if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(dbPath, []byte("sqlite"), 0o600); err != nil {
		t.Fatal(err)
	}
	gitExec(t, root, "init", "-b", "main")
	bin := writeFakeDevMap(t, `
for arg in "$@"; do
  case "$arg" in
    status)
      echo '{"db_path":"/tmp/devmap.sqlite","generation_id":4,"node_count":42,"edge_count":15,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"host_contract_version":2,"reader_ready":true,"query_ready":true,"capabilities":{"blast":true}}'
      exit 0
      ;;
    blast)
      echo '{"change":"a..b","complete":true,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[],"unattributed":[],"truncated":true,"result_truncation":{"arrays":[{"pointer":"/impacted","kept":0,"total":9}],"arrays_total":1,"budget_bytes":10,"original_bytes":20}}'
      exit 0
      ;;
  esac
done
echo '{}'
`)
	subject, err := BlastASTSubject(context.Background(), root, "HEAD~1", devmap.New(bin, root))
	if err == nil || !strings.Contains(err.Error(), "result_truncation") {
		t.Fatalf("subject=%q err=%v, want a refusal naming the cut", subject, err)
	}
}
