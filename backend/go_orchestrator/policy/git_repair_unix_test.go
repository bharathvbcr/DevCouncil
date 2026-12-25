//go:build unix

package policy

import (
	"errors"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// A record nobody can read leaves the gate without a git of the user's. The
// repair that mends it is judged by the records, not by asking git.
func TestARepairIsJudgedWithoutAGitWhenARecordCannotBeRead(t *testing.T) {
	for _, tt := range []struct {
		name   string
		damage func(t *testing.T, gitdir string)
		reason string // why the gate refuses the repair, or ""
	}{
		{"emptied", func(t *testing.T, gitdir string) { mustWrite(t, gitdir, "") }, ""},
		{"missing", func(t *testing.T, gitdir string) {
			if err := os.Remove(gitdir); err != nil {
				t.Fatal(err)
			}
		}, ""},
		{"locked", func(t *testing.T, gitdir string) {
			if err := os.Chmod(gitdir, 0); err != nil {
				t.Fatal(err)
			}
			if _, err := os.ReadFile(gitdir); err == nil {
				t.Skip("this user can read every file")
			}
		}, recordsUnread},
	} {
		t.Run(tt.name, func(t *testing.T) {
			r := newVerifyRepo(t)
			records, err := filepath.Glob(filepath.Join(r.main, ".git", "worktrees", "*", "gitdir"))
			if err != nil || len(records) == 0 {
				t.Fatalf("records: %q (%v)", records, err)
			}
			bin := filepath.Join(filepath.Dir(r.main), "bin")
			plantProgram(t, filepath.Join(bin, "git"))
			t.Setenv("PATH", bin)
			if _, err := findGit(t.Context(), r.main); err != nil {
				t.Fatalf("before the damage: %v", err)
			}
			for _, record := range records {
				tt.damage(t, record)
			}
			var unread *proc.WorktreesUnreadError
			if git, err := searchGit(t.Context(), r.main); !errors.As(err, &unread) {
				t.Fatalf("found %q (%v), want a WorktreesUnreadError", git.Path, err)
			}
			if tt.reason != "" {
				refusedBecause(t, r.main, repair(), tt.reason)
				return
			}
			allowedHost(t, r.main, repair())
		})
	}
}
