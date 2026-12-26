package repocache

import (
	"bytes"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

// A repository can hold a program called git in a directory that PATH names.
// Reading its history must run the git outside it.
func TestRunGitIODoesNotRunAGitFromTheRepository(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("the planted git is a shell script")
	}
	repo := t.TempDir()
	if out, err := exec.Command("git", "init", "-q", repo).CombinedOutput(); err != nil {
		t.Fatalf("git init: %v\n%s", err, out)
	}
	bin := filepath.Join(repo, "bin")
	if err := os.Mkdir(bin, 0o755); err != nil {
		t.Fatal(err)
	}
	ran := filepath.Join(t.TempDir(), "ran")
	script := "#!/bin/sh\n: > '" + ran + "'\n"
	if err := os.WriteFile(filepath.Join(bin, "git"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))

	var out bytes.Buffer
	err := runGitIO(t.Context(), repo, os.Environ(), nil, &out, "rev-parse", "--is-inside-work-tree")
	if _, statErr := os.Stat(ran); statErr == nil {
		t.Fatal("ran the git that the repository holds")
	}
	if err != nil || strings.TrimSpace(out.String()) != "true" {
		t.Fatalf("git outside the repository: output %q, error %v", out.String(), err)
	}
}
