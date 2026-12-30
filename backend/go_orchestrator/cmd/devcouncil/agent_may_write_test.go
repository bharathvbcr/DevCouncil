package main

import (
	"path/filepath"
	"runtime"
	"testing"
)

func TestWithoutVerbatimPrefix(t *testing.T) {
	for path, want := range map[string]string{
		`\\?\C:\Users\me\main\.devmap\devmap.sqlite`: `C:\Users\me\main\.devmap\devmap.sqlite`,
		`\\?\UNC\server\share\devmap.sqlite`:         `\\server\share\devmap.sqlite`,
		`\\?\Volume{b75e2c83}\devmap.sqlite`:         `\\?\Volume{b75e2c83}\devmap.sqlite`,
		`C:\main\devmap.sqlite`:                      `C:\main\devmap.sqlite`,
		`/main/devmap.sqlite`:                        `/main/devmap.sqlite`,
	} {
		if got := withoutVerbatimPrefix(path); got != want {
			t.Errorf("withoutVerbatimPrefix(%q) = %q, want %q", path, got, want)
		}
	}
}

// devmap canonicalises the store a worktree was seeded from, which on Windows gives
// it a prefix the write ladder refuses for every file. That refusal was taken for
// "no task can reach it", so a store in the temp directory was believed.
func TestAPathTheLadderCannotReadIsNotOutOfReach(t *testing.T) {
	root := t.TempDir()
	if !agentMayWrite(root, `\\?\Volume{b75e2c83}\main:x\devmap.sqlite`) {
		t.Error("a path the ladder cannot read counts as out of the agent's reach")
	}
	if runtime.GOOS != "windows" {
		return
	}
	// Temp files are open to an agent only when its repository is outside the temp directory.
	temp, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	t.Setenv("TMP", temp)
	if stored := `\\?\` + filepath.Join(temp, "main", "devmap.sqlite"); !agentMayWrite(root, stored) {
		t.Errorf("%s is in the temp directory and counts as out of the agent's reach", stored)
	}
	if stored := `\\?\C:\Users\someone\main\.devmap\devmap.sqlite`; agentMayWrite(root, stored) {
		t.Errorf("%s is outside the repository and the temp directory and counts as writable", stored)
	}
}
