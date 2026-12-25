package prgateapp

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"math/rand"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestHardenedGitOutputLimitIsAnErrorNotATruncation(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	content := strings.Repeat("x", 1000)
	fx.commitFile("blob.txt", content, "blob")

	got, err := runHardenedGitBytes(context.Background(), fx.workDir, os.Environ(), 1000, "show", "HEAD:blob.txt")
	if err != nil || string(got) != content {
		t.Fatalf("output of exactly the limit: %d bytes, %v", len(got), err)
	}
	got, err = runHardenedGitBytes(context.Background(), fx.workDir, os.Environ(), 999, "show", "HEAD:blob.txt")
	if err == nil || got != nil {
		t.Fatalf("one byte over the limit returned %d bytes, %v", len(got), err)
	}
}

// TestStreamedDiffDigestsMatchGit checks the streamed digests against git's own
// output for a diff far larger than any pipe or copy buffer.
func TestStreamedDiffDigestsMatchGit(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("a.txt", "one\n", "base")
	blob := make([]byte, 3<<20)
	rand.New(rand.NewSource(1)).Read(blob)
	fx.commitFile("big.bin", string(blob), "binary")
	headSHA := fx.commitFile("a.txt", "two\n", "text")

	raw, err := exec.Command("git", "-C", fx.workDir, "diff", "--no-ext-diff", "--no-textconv", "--binary", baseSHA, headSHA).Output()
	if err != nil || len(raw) < len(blob) {
		t.Fatalf("git diff: %d bytes, %v", len(raw), err)
	}
	patchID := exec.Command("git", "-C", fx.workDir, "patch-id", "--stable")
	patchID.Stdin = bytes.NewReader(raw)
	wantID, err := patchID.Output()
	if err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	gotID, err := computeGitPatchID(ctx, fx.workDir, os.Environ(), baseSHA, headSHA)
	if err != nil || gotID == "" || gotID != strings.Fields(string(wantID))[0] {
		t.Errorf("patch-id = %q, %v; want %q", gotID, err, wantID)
	}
	sum := sha256.Sum256(raw)
	gotDigest, err := computeExactDiffDigest(ctx, fx.workDir, os.Environ(), baseSHA, headSHA)
	if err != nil || gotDigest != hex.EncodeToString(sum[:]) {
		t.Errorf("digest = %q, %v; want %x", gotDigest, err, sum)
	}

	// No difference is "", not the digest of nothing; a failed diff is an error,
	// not an empty diff.
	missing := strings.Repeat("0", 40)
	for name, compute := range map[string]func(context.Context, string, []string, string, string) (string, error){
		"patch-id": computeGitPatchID, "digest": computeExactDiffDigest,
	} {
		if got, err := compute(ctx, fx.workDir, os.Environ(), headSHA, headSHA); got != "" || err != nil {
			t.Errorf("%s of an empty diff = %q, %v", name, got, err)
		}
		if got, err := compute(ctx, fx.workDir, os.Environ(), baseSHA, missing); got != "" || err == nil {
			t.Errorf("%s of a failed diff = %q, %v", name, got, err)
		}
	}
}

func TestHardenedGitIsNotTheCheckouts(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("the planted git is a shell script")
	}
	fx := newGitHTTPFixture(t, "")
	fx.commitFile("a.txt", "a", "a")
	bin := filepath.Join(fx.workDir, "bin")
	if err := os.Mkdir(bin, 0o755); err != nil {
		t.Fatal(err)
	}
	// #nosec G306 -- an executable stand-in; the execute bit is the point.
	if err := os.WriteFile(filepath.Join(bin, "git"), []byte("#!/bin/sh\necho made up\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	got, err := runHardenedGit(t.Context(), fx.workDir, os.Environ(), "show", "HEAD:a.txt")
	if err != nil || got != "a" {
		t.Fatalf("git said %q (%v), want a", got, err)
	}
}
