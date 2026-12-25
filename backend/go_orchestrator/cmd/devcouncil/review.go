package main

import (
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

const reviewHelp = `devcouncil review — the independent reviews llm_review criteria are proved by

An acceptance criterion whose verification_method is llm_review is discharged
by a recorded review of exactly the content under verification: reviewers that
provably did not see the author's context (isolation probe passed), at least
two of them, against a rubric file in this repository, with no blocker left
open, and signed by a key the repository trusts. The harness that ran the
reviewers signs and records it; the private key lives outside the repository.
An agent cannot forge a review it cannot sign.

The same trusted keys sign stub waivers. A stub an allow-stub comment declares
still blocks verification until a person signs a waiver for it.

Usage:
  devcouncil review subject [--json] [--project-root DIR]
      Name the working tree's content, as a review must ("tree-sha256:<digest>").
  devcouncil review keygen --key-id ID --out KEY.json
      Make a signing key. Writes the private key to KEY.json (0600, keep it
      outside the repository) and prints the line to add to
      .devcouncil/review_signers.json.
  devcouncil review record --file RECORD.json [--sign-key KEY.json] [--json] [--project-root DIR]
      Record one review (a dc.ReviewRecord, schema 2). --sign-key signs an
      unsigned record; without it the record must already carry the harness's
      signature. Run by the harness or a person, never by the agent reviewed.
  devcouncil review list --task ID [--criterion AC] [--json] [--project-root DIR]
      List a task's reviews, newest first.
  devcouncil review waive-stub --path P --reason R [--task ID] --sign-key KEY.json [--json] [--project-root DIR]
      Sign a waiver for the stubs in P declared with "allow-stub: R" and add it
      to .devcouncil/stub_waivers.json. P is relative to the repository root and
      R is the reason the comment gives. --task limits the waiver to one task.
      Run by a person, never by the agent whose stub it waives.

A record names its subject_hash; verify uses only a review whose subject is the
content it is verifying and whose signature checks against a trusted key, so a
change made after a review needs a new one.
`

// maxReviewFile bounds the record read; the store refuses a larger one anyway.
const maxReviewFile = 1 << 20

func runReview(args []string) int {
	if len(args) < 1 {
		console.Error(reviewHelp)
		return 2
	}
	switch args[0] {
	case "-h", "--help":
		console.Error(reviewHelp)
		return 0
	case "subject":
		return runReviewSubject(args[1:])
	case "record":
		return runReviewRecord(args[1:])
	case "list":
		return runReviewList(args[1:])
	case "waive-stub":
		return runReviewWaiveStub(args[1:])
	case "keygen":
		return runReviewKeygen(args[1:])
	default:
		console.Errorf("unknown review subcommand: %s\n", args[0])
		console.Error(reviewHelp)
		return 2
	}
}

func runReviewSubject(args []string) int {
	f, ok := parseTaskFlags(args)
	if !ok {
		return 2
	}
	if len(f.rest) != 0 {
		console.Errorln("usage: devcouncil review subject [--json]")
		return 2
	}
	root, err := resolveRoot(f.root)
	if err != nil {
		console.Errorf("review subject: %v\n", err)
		return 2
	}
	subject, err := verify.WorkingTreeSubject(console.Context(), root)
	if err != nil {
		console.Errorf("review subject: %v\n", err)
		return 1
	}
	if f.json {
		if err := console.JSON(map[string]any{"ok": true, "subject_hash": subject}); err != nil {
			return 1
		}
		return 0
	}
	console.Println(subject)
	return 0
}

func runReviewRecord(args []string) int {
	f, ok := parseTaskFlags(args, "--file", "--sign-key")
	if !ok {
		return 2
	}
	path := f.named["--file"]
	if path == "" || len(f.rest) != 0 {
		console.Errorln("usage: devcouncil review record --file RECORD.json [--sign-key KEY.json]")
		return 2
	}
	root, err := resolveRoot(f.root)
	if err != nil {
		console.Errorf("review record: %v\n", err)
		return 2
	}
	data, err := readBounded(path, maxReviewFile)
	if err != nil {
		console.Errorf("review record: %v\n", err)
		return 1
	}
	// With --sign-key the record arrives unsigned and is signed here; without
	// it, the record must already carry the harness's signature. Either way
	// the stored record is signed, and verify discharges only a signed one.
	var record dc.ReviewRecord
	if keyPath := f.named["--sign-key"]; keyPath != "" {
		keyID, priv, err := dc.LoadSigningKey(keyPath)
		if err != nil {
			console.Errorf("review record: %v\n", err)
			return 1
		}
		record, err = dc.DecodeAndSign(data, keyID, priv)
		if err != nil {
			console.Errorf("review record: %v\n", err)
			return 1
		}
	} else if record, err = dc.DecodeReviewRecord(data); err != nil {
		console.Errorf("review record: %v\n", err)
		return 1
	}
	client, _, err := taskClient(root, false)
	if err != nil {
		console.Errorf("review record: %v\n", err)
		return 1
	}
	defer client.Close()
	ctx := console.Context()
	id, err := client.ReviewAppend(ctx, record)
	if err != nil {
		console.Errorf("review record: %v\n", err)
		return 1
	}
	// Recorded either way: the record says what was reviewed, and a record of
	// content that has since moved is still a true account of a review. Whether
	// it is the content here now is reported, because only then will verify
	// use it.
	current, subjectErr := verify.WorkingTreeSubject(ctx, root)
	matches := subjectErr == nil && current == record.SubjectHash
	if f.json {
		out := map[string]any{"ok": true, "review_id": id, "subject_hash": record.SubjectHash,
			"matches_working_tree": matches}
		if subjectErr != nil {
			out["working_tree_error"] = subjectErr.Error()
		} else {
			out["working_tree_subject"] = current
		}
		if err := console.JSON(out); err != nil {
			return 1
		}
		return 0
	}
	console.Printf("recorded review %d of %s for %s/%s\n", id, record.SubjectHash, record.TaskID, record.AcceptanceCriterionID)
	switch {
	case subjectErr != nil:
		console.Printf("  the working tree could not be named (%v); verify will match this review only to %s\n", subjectErr, record.SubjectHash)
	case !matches:
		console.Printf("  the working tree is now %s, not the reviewed content: verify will not use this review until they match\n", current)
	}
	return 0
}

func runReviewList(args []string) int {
	f, ok := parseTaskFlags(args, "--task", "--criterion")
	if !ok {
		return 2
	}
	task := f.named["--task"]
	if task == "" || len(f.rest) != 0 {
		console.Errorln("usage: devcouncil review list --task ID [--criterion AC]")
		return 2
	}
	client, _, err := taskClient(f.root, false)
	if err != nil {
		console.Errorf("review list: %v\n", err)
		return taskClientExit(err)
	}
	defer client.Close()
	reviews, err := client.Reviews(console.Context(), task, f.named["--criterion"])
	if err != nil {
		console.Errorf("review list: %v\n", err)
		return 1
	}
	if f.json {
		rows := make([]map[string]any, 0, len(reviews))
		for _, r := range reviews {
			row := map[string]any{"review_id": r.ID, "subject_hash": r.SubjectHash, "recorded_at": r.RecordedAt}
			if r.Err != nil {
				row["error"] = r.Err.Error()
			} else {
				row["record"] = r.Record
			}
			rows = append(rows, row)
		}
		if err := console.JSON(map[string]any{"ok": true, "task_id": task, "reviews": rows}); err != nil {
			return 1
		}
		return 0
	}
	if len(reviews) == 0 {
		console.Printf("no reviews recorded for %s\n", task)
		return 0
	}
	for _, r := range reviews {
		if r.Err != nil {
			console.Printf("%d  %s  %s  UNREADABLE: %v\n", r.ID, r.RecordedAt, r.SubjectHash, r.Err)
			continue
		}
		rec := r.Record
		console.Printf("%d  %s  %s  %s  isolation=%s  reviewers=%d/%d  findings=%d\n",
			r.ID, r.RecordedAt, rec.AcceptanceCriterionID, r.SubjectHash, rec.Isolation.Probe,
			rec.CompletedReviewers(), len(rec.Reviewers), len(rec.Findings))
	}
	return 0
}

func runReviewKeygen(args []string) int {
	f, ok := parseTaskFlags(args, "--key-id", "--out")
	if !ok {
		return 2
	}
	keyID, out := f.named["--key-id"], f.named["--out"]
	if keyID == "" || out == "" || len(f.rest) != 0 {
		console.Errorln("usage: devcouncil review keygen --key-id ID --out KEY.json")
		return 2
	}
	keyFile, signerLine, err := dc.GenerateSigningKey(keyID)
	if err != nil {
		console.Errorf("review keygen: %v\n", err)
		return 1
	}
	// Never overwrites an existing key, and the file is owner-only (0600, or an
	// owner-only DACL on Windows) before any secret byte is written, which
	// LoadSigningKey also enforces on read.
	file, err := dc.CreateSigningKeyFile(out)
	if err != nil {
		console.Errorf("review keygen: %v\n", err)
		return 1
	}
	if _, err := file.Write(keyFile); err != nil {
		file.Close()
		console.Errorf("review keygen: %v\n", err)
		return 1
	}
	if err := file.Close(); err != nil {
		console.Errorf("review keygen: %v\n", err)
		return 1
	}
	if f.json {
		if err := console.JSON(map[string]any{"ok": true, "key_id": keyID, "key_file": out, "signer_line": signerLine}); err != nil {
			return 1
		}
		return 0
	}
	console.Printf("wrote the private key to %s (keep it outside the repository)\n", out)
	console.Printf("add this to %s:\n  %s\n", dc.ReviewSignersRel, signerLine)
	return 0
}

// runReviewWaiveStub signs one stub waiver and records it. The waiver is
// refused, not recorded, when verify would not honour it: a waiver that
// silently authorizes nothing reads as a stub that was approved.
func runReviewWaiveStub(args []string) int {
	f, ok := parseTaskFlags(args, "--path", "--reason", "--task", "--sign-key")
	if !ok {
		return 2
	}
	keyPath := f.named["--sign-key"]
	if f.named["--path"] == "" || f.named["--reason"] == "" || keyPath == "" || len(f.rest) != 0 {
		console.Errorln("usage: devcouncil review waive-stub --path P --reason R [--task ID] --sign-key KEY.json")
		return 2
	}
	root, err := resolveRoot(f.root)
	if err != nil {
		console.Errorf("review waive-stub: %v\n", err)
		return 2
	}
	waiver, err := dc.NewStubWaiver(f.named["--task"], f.named["--path"], f.named["--reason"])
	if err != nil {
		console.Errorf("review waive-stub: %v\n", err)
		return 2
	}
	keyID, priv, err := dc.LoadSigningKey(keyPath)
	if err != nil {
		console.Errorf("review waive-stub: %v\n", err)
		return 1
	}
	if err := waiver.Sign(keyID, priv); err != nil {
		console.Errorf("review waive-stub: %v\n", err)
		return 1
	}
	signers, err := dc.LoadReviewSigners(root)
	if err != nil {
		console.Errorf("review waive-stub: %v\n", err)
		return 1
	}
	if err := waiver.VerifySignature(signers); err != nil {
		console.Errorf("review waive-stub: %v; nothing was recorded\n", err)
		return 1
	}
	added, err := dc.AppendStubWaiver(root, waiver)
	if err != nil {
		console.Errorf("review waive-stub: %v\n", err)
		return 1
	}
	// Reported rather than refused: the waiver may be signed before the
	// comment is written, but one whose reason matches no comment waives
	// nothing, and the person who signed it should hear so now.
	marked := declaresStub(filepath.Join(root, filepath.FromSlash(waiver.Path)), waiver.Reason)
	if f.json {
		if err := console.JSON(map[string]any{"ok": true, "added": added, "waiver": waiver,
			"waivers_file": dc.StubWaiversRel, "marker_found": marked}); err != nil {
			return 1
		}
		return 0
	}
	scope := "every task"
	if waiver.TaskID != "" {
		scope = "task " + waiver.TaskID
	}
	if added {
		console.Printf("waived the stubs in %s declared %q, for %s, in %s\n", waiver.Path, waiver.Reason, scope, dc.StubWaiversRel)
	} else {
		console.Printf("%s already holds this waiver\n", dc.StubWaiversRel)
	}
	if !marked {
		console.Printf("  %s has no `allow-stub: %s` comment now: this waives nothing until it does\n", waiver.Path, waiver.Reason)
	}
	return 0
}

// maxStubSource bounds the source file declaresStub reads.
const maxStubSource = 16 << 20

// stubMarker is the declaration dcverify looks for, which it matches in any case.
var stubMarker = regexp.MustCompile(`(?i)allow-stub`)

// declaresStub reports whether a line of the file at path declares a stub with
// this reason. It is a hint for the person signing: verify decides from the
// comment itself. A file that cannot be read declares nothing.
func declaresStub(path, reason string) bool {
	if info, err := os.Stat(path); err != nil || !info.Mode().IsRegular() {
		return false
	}
	data, err := readBounded(path, maxStubSource)
	if err != nil {
		return false
	}
	for _, line := range strings.Split(string(data), "\n") {
		if at := stubMarker.FindStringIndex(line); at != nil && strings.Contains(line[at[1]:], reason) {
			return true
		}
	}
	return false
}

// readBounded reads at most limit bytes of path, refusing a larger file
// rather than reading a prefix of it.
func readBounded(path string, limit int64) ([]byte, error) {
	file, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	data, err := io.ReadAll(io.LimitReader(file, limit+1))
	if err != nil {
		return nil, err
	}
	if int64(len(data)) > limit {
		return nil, fmt.Errorf("%s is larger than the %d bytes read here", path, limit)
	}
	return data, nil
}
